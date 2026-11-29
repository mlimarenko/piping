//! Portal search orchestration: per-category authorization, bounded provider
//! execution and the grouped envelope.
//!
//! Provider authorization, queries and queue time share one request deadline.
//! Providers run concurrently with a fixed
//! [`SEARCH_PROVIDER_CONCURRENCY`] window and are assembled in registration
//! order, which keeps the category order stable regardless of completion order.

use std::time::Duration;

use futures_util::stream::{self, StreamExt};

use crate::config::constants::{SEARCH_PROVIDER_CONCURRENCY, SEARCH_REQUEST_TIMEOUT};
use crate::errors::AppError;
use crate::search::domain::query::ValidatedSearchQuery;
use crate::search::domain::result::{SearchCategory, SearchCategoryResult, SearchResponse};

use super::provider::{SearchProvider, SearchProviderPage};

/// Runs every requested and authorized provider.
///
/// - A provider that denies the caller is omitted, not reported as empty.
/// - A provider that fails or exceeds its bound yields `status: unavailable`
///   with no rows and no fabricated total; the log carries a closed failure
///   class and the error class, never the query, provider payload or error text.
/// - Authentication and validation errors are the request's own outcome and
///   propagate unchanged, so the retired inventory route's `401`/`400`
///   responses keep their meaning.
///
/// Cancellation follows the caller: dropping the request future drops the
/// concurrency window and every in-flight provider query with it.
pub async fn search(
    request: &ValidatedSearchQuery,
    providers: &[Box<dyn SearchProvider + '_>],
) -> Result<SearchResponse, AppError> {
    search_with_bound(request, providers, SEARCH_REQUEST_TIMEOUT).await
}

async fn search_with_bound(
    request: &ValidatedSearchQuery,
    providers: &[Box<dyn SearchProvider + '_>],
    bound: Duration,
) -> Result<SearchResponse, AppError> {
    let deadline = tokio::time::Instant::now() + bound;
    let mut attempts = Vec::with_capacity(providers.len());
    for provider in providers {
        if request.includes_category(provider.category()) {
            attempts.push(provider_run(provider.as_ref(), request, deadline));
        }
    }
    let runs = stream::iter(attempts).buffered(SEARCH_PROVIDER_CONCURRENCY);
    futures_util::pin_mut!(runs);

    let mut categories = Vec::new();
    while let Some(outcome) = runs.next().await {
        match outcome {
            ProviderOutcome::Page(category, page) => {
                categories.push(SearchCategoryResult::ok(category, page.items, page.total));
            }
            ProviderOutcome::Denied => {}
            ProviderOutcome::Unavailable(category, failure) => {
                tracing::warn!(
                    target: "piping_backend::contexts::search::application::service",
                    category = category.token(),
                    failure = failure.class(),
                    "search provider unavailable"
                );
                categories.push(SearchCategoryResult::unavailable(category));
            }
            ProviderOutcome::Rejected(error) => return Err(error),
        }
    }
    Ok(SearchResponse {
        categories,
        limit: request.limit(),
        offset: request.offset(),
    })
}

/// A queued provider cannot extend the deadline by starting a fresh timeout.
async fn provider_run(
    provider: &dyn SearchProvider,
    request: &ValidatedSearchQuery,
    deadline: tokio::time::Instant,
) -> ProviderOutcome {
    let category = provider.category();
    if tokio::time::Instant::now() >= deadline {
        return ProviderOutcome::Unavailable(category, ProviderFailure::TimedOut);
    }
    match tokio::time::timeout_at(deadline, provider_attempt(provider, request)).await {
        Ok(Ok(ProviderAttempt::Page(page))) => ProviderOutcome::Page(category, page),
        Ok(Ok(ProviderAttempt::Denied)) => ProviderOutcome::Denied,
        Ok(Err(error)) if request_rejection(&error) => ProviderOutcome::Rejected(error),
        Ok(Err(error)) => {
            ProviderOutcome::Unavailable(category, ProviderFailure::Failed(error_class(&error)))
        }
        Err(_) => ProviderOutcome::Unavailable(category, ProviderFailure::TimedOut),
    }
}

async fn provider_attempt(
    provider: &dyn SearchProvider,
    request: &ValidatedSearchQuery,
) -> Result<ProviderAttempt, AppError> {
    if !provider.is_available().await? {
        return Ok(ProviderAttempt::Denied);
    }
    Ok(ProviderAttempt::Page(provider.search(request).await?))
}

enum ProviderAttempt {
    Denied,
    Page(SearchProviderPage),
}

enum ProviderOutcome {
    Page(SearchCategory, SearchProviderPage),
    /// The caller may not read this category, so it is omitted from the
    /// envelope; the category itself is not reported.
    Denied,
    Unavailable(SearchCategory, ProviderFailure),
    Rejected(AppError),
}

/// Closed failure vocabulary for an unavailable category. No provider error
/// text, query text or payload reaches the log through this path.
enum ProviderFailure {
    TimedOut,
    Failed(&'static str),
}

impl ProviderFailure {
    fn class(&self) -> &'static str {
        match self {
            Self::TimedOut => "timeout",
            Self::Failed(class) => class,
        }
    }
}

/// Authentication, authorization and validation are the request's answer, not a
/// provider outage: propagate them instead of degrading to `unavailable`.
fn request_rejection(error: &AppError) -> bool {
    matches!(
        error,
        AppError::Auth(_) | AppError::Forbidden(_) | AppError::Validation(_)
    )
}

/// Closed classification of an `AppError` variant for the unavailable log.
/// Messages are deliberately dropped: they may carry a query, a URL or a
/// provider payload.
fn error_class(error: &AppError) -> &'static str {
    match error {
        AppError::Auth(_) => "auth",
        AppError::Forbidden(_) => "forbidden",
        AppError::Validation(_)
        | AppError::ValidationFields(_)
        | AppError::ValidationJson(_)
        | AppError::ValidationUuid(_) => "validation",
        AppError::Database(_) | AppError::DatabaseSource(_) => "database",
        AppError::DatabaseUnavailable(_) => "database_unavailable",
        AppError::Redis(_) | AppError::RedisSource(_) => "redis",
        AppError::Config(_) | AppError::ConfigSource(_) | AppError::InvalidConfig(_) => "config",
        AppError::External(_) | AppError::ExternalSource(_) => "external",
        AppError::NotFound(_) => "not_found",
        AppError::Conflict(_) => "conflict",
        AppError::DeleteBlocked(_) => "delete_blocked",
        AppError::PayloadTooLarge(_) => "payload_too_large",
        AppError::TooManyRequests(_) => "too_many_requests",
        AppError::MissingSecret(_) => "missing_secret",
        AppError::Provider(_) => "provider",
        AppError::Internal(_) => "internal",
        AppError::LicenseIssuerDenied(_)
        | AppError::LicenseResponseInvalid
        | AppError::LicenseEntitlementInvalid(_)
        | AppError::LicenseRefreshSuperseded => "license",
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use uuid::Uuid;

    use super::*;
    use crate::search::application::SearchProviderPage;
    use crate::search::domain::query::SearchQuery;
    use crate::search::domain::result::{
        SearchCategoryStatus, SearchDestination, SearchIdentity, SearchResult,
    };

    fn request(categories: &str) -> ValidatedSearchQuery {
        SearchQuery {
            q: Some("host".into()),
            categories: (!categories.is_empty()).then(|| categories.to_owned()),
            types: None,
            filters: None,
            limit: Some(20),
            offset: Some(5),
        }
        .validate()
        .unwrap()
    }

    fn result(category: SearchCategory) -> SearchResult {
        SearchResult {
            category,
            identity: SearchIdentity::Record {
                record_type: "access.user".into(),
                record_id: Uuid::now_v7().to_string(),
                label: "operator".into(),
            },
            destination: SearchDestination::section("access-control", Some("operator".into())),
            matches: Vec::new(),
        }
    }

    struct Stub {
        category: SearchCategory,
        available: Result<bool, AppError>,
        outcome: Outcome,
    }

    enum Outcome {
        Page(Vec<SearchResult>, i64),
        Failed,
        Hung,
    }

    fn unavailable_error() -> AppError {
        AppError::Database("policy lookup failed".into())
    }

    #[async_trait]
    impl SearchProvider for Stub {
        fn category(&self) -> SearchCategory {
            self.category
        }

        async fn is_available(&self) -> Result<bool, AppError> {
            match &self.available {
                Ok(value) => Ok(*value),
                Err(AppError::Auth(message)) => Err(AppError::Auth(message.clone())),
                Err(AppError::Forbidden(message)) => Err(AppError::Forbidden(message.clone())),
                Err(_) => Err(unavailable_error()),
            }
        }

        async fn search(
            &self,
            _request: &ValidatedSearchQuery,
        ) -> Result<SearchProviderPage, AppError> {
            match &self.outcome {
                Outcome::Page(items, total) => Ok(SearchProviderPage {
                    items: items.clone(),
                    total: *total,
                }),
                Outcome::Failed => Err(AppError::Database("provider query failed".into())),
                Outcome::Hung => {
                    tokio::time::sleep(Duration::from_secs(3600)).await;
                    Ok(SearchProviderPage {
                        items: Vec::new(),
                        total: 0,
                    })
                }
            }
        }
    }

    fn stub(
        category: SearchCategory,
        available: Result<bool, AppError>,
        outcome: Outcome,
    ) -> Box<dyn SearchProvider> {
        Box::new(Stub {
            category,
            available,
            outcome,
        })
    }

    /// Provider whose authorization lookup and query each sleep, so a test can
    /// observe which stage the shared bound covers.
    struct TimedStub {
        category: SearchCategory,
        authorization_delay: Duration,
        query_delay: Duration,
        concurrency: Option<Arc<ConcurrencyProbe>>,
    }

    struct ConcurrencyProbe {
        active: AtomicUsize,
        peak: AtomicUsize,
    }

    impl ConcurrencyProbe {
        fn new() -> Self {
            Self {
                active: AtomicUsize::new(0),
                peak: AtomicUsize::new(0),
            }
        }

        fn enter(&self) {
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(active, Ordering::SeqCst);
        }

        fn leave(&self) {
            self.active.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl SearchProvider for TimedStub {
        fn category(&self) -> SearchCategory {
            self.category
        }

        async fn is_available(&self) -> Result<bool, AppError> {
            if let Some(probe) = &self.concurrency {
                probe.enter();
            }
            tokio::time::sleep(self.authorization_delay).await;
            if let Some(probe) = &self.concurrency {
                probe.leave();
            }
            Ok(true)
        }

        async fn search(
            &self,
            _request: &ValidatedSearchQuery,
        ) -> Result<SearchProviderPage, AppError> {
            tokio::time::sleep(self.query_delay).await;
            Ok(SearchProviderPage {
                items: vec![result(self.category)],
                total: 1,
            })
        }
    }

    #[tokio::test]
    async fn assembled_envelope_carries_totals_limits_and_only_authorized_categories() {
        let providers = vec![
            stub(
                SearchCategory::Access,
                Ok(true),
                Outcome::Page(vec![result(SearchCategory::Access)], 7),
            ),
            stub(
                SearchCategory::Monitoring,
                Ok(false),
                Outcome::Page(Vec::new(), 99),
            ),
        ];
        let response = search(&request(""), &providers).await.unwrap();
        assert_eq!(response.limit, 20);
        assert_eq!(response.offset, 5);
        assert_eq!(response.categories.len(), 1);
        assert_eq!(response.categories[0].category, SearchCategory::Access);
        assert_eq!(response.categories[0].status, SearchCategoryStatus::Ok);
        assert_eq!(response.categories[0].total, 7);
        assert_eq!(response.categories[0].items.len(), 1);
    }

    #[tokio::test]
    async fn denied_and_unsolicited_providers_are_omitted() {
        let providers = vec![
            stub(
                SearchCategory::Access,
                Ok(false),
                Outcome::Page(Vec::new(), 3),
            ),
            stub(
                SearchCategory::Automation,
                Ok(true),
                Outcome::Page(Vec::new(), 4),
            ),
        ];
        let response = search(&request("inventory,access"), &providers)
            .await
            .unwrap();
        assert!(response.categories.is_empty());
    }

    #[tokio::test]
    async fn provider_failure_reports_unavailable_without_a_total() {
        let providers = vec![stub(SearchCategory::Inventory, Ok(true), Outcome::Failed)];
        let response = search(&request(""), &providers).await.unwrap();
        assert_eq!(response.categories.len(), 1);
        let category = &response.categories[0];
        assert_eq!(category.category, SearchCategory::Inventory);
        assert_eq!(category.status, SearchCategoryStatus::Unavailable);
        assert!(category.items.is_empty());
        assert_eq!(category.total, 0);
    }

    #[tokio::test]
    async fn bounded_provider_reports_unavailable_instead_of_hanging() {
        let providers = vec![stub(SearchCategory::Inventory, Ok(true), Outcome::Hung)];
        let response = search_with_bound(&request(""), &providers, Duration::from_millis(1))
            .await
            .unwrap();
        assert_eq!(
            response.categories[0].status,
            SearchCategoryStatus::Unavailable
        );
    }

    #[tokio::test]
    async fn expired_deadline_does_not_start_provider_authorization() {
        struct AuthorizationProbe(Arc<AtomicUsize>);

        #[async_trait]
        impl SearchProvider for AuthorizationProbe {
            fn category(&self) -> SearchCategory {
                SearchCategory::Access
            }

            async fn is_available(&self) -> Result<bool, AppError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(true)
            }

            async fn search(
                &self,
                _request: &ValidatedSearchQuery,
            ) -> Result<SearchProviderPage, AppError> {
                Ok(SearchProviderPage {
                    items: Vec::new(),
                    total: 0,
                })
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let provider = AuthorizationProbe(calls.clone());
        let outcome = provider_run(&provider, &request(""), tokio::time::Instant::now()).await;
        assert!(matches!(
            outcome,
            ProviderOutcome::Unavailable(SearchCategory::Access, ProviderFailure::TimedOut)
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn hung_authorization_is_covered_by_the_same_bound() {
        let providers = vec![Box::new(TimedStub {
            category: SearchCategory::Access,
            authorization_delay: Duration::from_secs(3600),
            query_delay: Duration::ZERO,
            concurrency: None,
        }) as Box<dyn SearchProvider>];
        let response = search_with_bound(&request(""), &providers, Duration::from_millis(10))
            .await
            .unwrap();
        assert_eq!(response.categories.len(), 1);
        assert_eq!(
            response.categories[0].status,
            SearchCategoryStatus::Unavailable
        );
        assert_eq!(response.categories[0].total, 0);
    }

    #[tokio::test]
    async fn provider_window_is_bounded_and_order_stays_stable() {
        let probe = Arc::new(ConcurrencyProbe::new());
        let mut providers: Vec<Box<dyn SearchProvider>> = Vec::new();
        for category in [
            SearchCategory::Access,
            SearchCategory::Integrations,
            SearchCategory::Automation,
            SearchCategory::Monitoring,
        ] {
            providers.push(Box::new(TimedStub {
                category,
                authorization_delay: Duration::from_millis(5),
                query_delay: Duration::from_millis(5),
                concurrency: Some(probe.clone()),
            }));
        }
        let response = search(&request(""), &providers).await.unwrap();
        assert!(
            probe.peak.load(Ordering::SeqCst) <= SEARCH_PROVIDER_CONCURRENCY,
            "provider concurrency exceeded the configured window"
        );
        let categories = response
            .categories
            .iter()
            .map(|category| category.category)
            .collect::<Vec<_>>();
        assert_eq!(
            categories,
            [
                SearchCategory::Access,
                SearchCategory::Integrations,
                SearchCategory::Automation,
                SearchCategory::Monitoring,
            ]
        );
    }

    #[tokio::test]
    async fn authentication_errors_are_the_request_outcome() {
        let providers = vec![stub(
            SearchCategory::Inventory,
            Err(AppError::Auth("Authentication required".into())),
            Outcome::Page(Vec::new(), 0),
        )];
        let error = search(&request(""), &providers).await.unwrap_err();
        assert!(matches!(error, AppError::Auth(_)));
    }

    #[tokio::test]
    async fn authorization_rejections_propagate_instead_of_degrading() {
        let providers = vec![stub(
            SearchCategory::Access,
            Err(AppError::Forbidden("Access denied".into())),
            Outcome::Page(Vec::new(), 1),
        )];
        let error = search(&request(""), &providers).await.unwrap_err();
        assert!(matches!(error, AppError::Forbidden(_)));
    }

    #[tokio::test]
    async fn authorization_lookup_failures_fail_closed_per_category() {
        let providers = vec![stub(
            SearchCategory::Access,
            Err(unavailable_error()),
            Outcome::Page(Vec::new(), 1),
        )];
        let response = search(&request(""), &providers).await.unwrap();
        assert_eq!(
            response.categories[0].status,
            SearchCategoryStatus::Unavailable
        );
    }
}
