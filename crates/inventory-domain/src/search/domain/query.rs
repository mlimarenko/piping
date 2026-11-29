//! Request shape and validation for `GET /api/v1/search`.

use serde::Deserialize;

use crate::errors::AppError;
use crate::inventory::domain::search::{
    InventorySearchQuery, SearchTerm, ValidatedInventorySearch,
};

use super::result::SearchCategory;

const INVALID_SEARCH: &str = "Invalid search";

/// Raw query of the canonical portal search route.
///
/// `types` and `filters` are the inventory provider's refinement: they keep the
/// inventory search owner's token and field-filter contract, and are rejected
/// when the caller explicitly excludes the inventory category.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct SearchQuery {
    pub q: Option<String>,
    pub categories: Option<String>,
    pub types: Option<String>,
    pub filters: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

/// Bounds-checked request. Query text, terms, types, filters, limit and offset
/// are validated by the inventory search owner, so the portal route cannot drift
/// from the existing inventory contract.
#[derive(Debug)]
pub struct ValidatedSearchQuery {
    /// Empty means every registered provider that authorizes this caller.
    pub categories: Vec<SearchCategory>,
    pub inventory: ValidatedInventorySearch,
}

impl ValidatedSearchQuery {
    pub fn limit(&self) -> u32 {
        self.inventory.limit
    }

    pub fn offset(&self) -> u32 {
        self.inventory.offset
    }

    pub fn includes_category(&self, category: SearchCategory) -> bool {
        self.categories.is_empty() || self.categories.contains(&category)
    }

    /// Normalized whole query, lowercased and whitespace-collapsed.
    ///
    /// Record providers rank a label against this exact string, so they share
    /// the inventory search owner's tokenization instead of normalizing again.
    pub fn query_text(&self) -> &str {
        &self.inventory.query
    }

    /// Deduplicated terms of the same normalized query. Empty for a blank
    /// request; a record provider must then return no rows rather than list a
    /// whole table.
    pub fn terms(&self) -> &[SearchTerm] {
        &self.inventory.terms
    }

    pub fn has_terms(&self) -> bool {
        !self.inventory.terms.is_empty()
    }
}

impl SearchQuery {
    pub fn validate(self) -> Result<ValidatedSearchQuery, AppError> {
        let invalid = || AppError::Validation(INVALID_SEARCH.to_owned());
        let mut categories = Vec::new();
        if let Some(raw) = self.categories.as_deref() {
            for token in raw.split(',') {
                let category = SearchCategory::from_token(token).ok_or_else(invalid)?;
                if !categories.contains(&category) {
                    categories.push(category);
                }
            }
        }
        let inventory_requested =
            categories.is_empty() || categories.contains(&SearchCategory::Inventory);
        if !inventory_requested && (self.types.is_some() || self.filters.is_some()) {
            return Err(invalid());
        }
        let inventory = InventorySearchQuery {
            q: self.q,
            types: self.types,
            filters: self.filters,
            limit: self.limit,
            offset: self.offset,
        }
        .validate()?;
        Ok(ValidatedSearchQuery {
            categories,
            inventory,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::constants::{DEFAULT_PAGINATION_LIMIT, MAX_INVENTORY_SEARCH_LIMIT};

    fn query() -> SearchQuery {
        SearchQuery {
            q: None,
            categories: None,
            types: None,
            filters: None,
            limit: None,
            offset: None,
        }
    }

    #[test]
    fn parses_and_deduplicates_canonical_categories() {
        let mut input = query();
        input.categories = Some("inventory,access,access".into());
        let validated = input.validate().unwrap();
        assert_eq!(
            validated.categories,
            [SearchCategory::Inventory, SearchCategory::Access]
        );
        assert!(validated.includes_category(SearchCategory::Access));
        assert!(!validated.includes_category(SearchCategory::Monitoring));
    }

    #[test]
    fn no_categories_selects_every_authorized_provider() {
        let validated = query().validate().unwrap();
        assert!(validated.categories.is_empty());
        assert!(validated.includes_category(SearchCategory::Inventory));
        assert_eq!(validated.limit(), DEFAULT_PAGINATION_LIMIT);
        assert_eq!(validated.offset(), 0);
    }

    #[test]
    fn rejects_unknown_and_empty_categories() {
        for raw in ["unknown", "inventory,", "", "Inventory"] {
            let mut input = query();
            input.categories = Some(raw.into());
            assert!(input.validate().is_err(), "accepted category {raw:?}");
        }
    }

    #[test]
    fn rejects_inventory_refinements_outside_the_inventory_category() {
        let mut input = query();
        input.categories = Some("access".into());
        input.types = Some("dcim.device".into());
        assert!(input.validate().is_err());
        let mut input = query();
        input.categories = Some("access".into());
        input.filters = Some("[]".into());
        assert!(input.validate().is_err());
    }

    #[test]
    fn keeps_the_inventory_query_contract() {
        let mut input = query();
        input.q = Some("SERVER".into());
        input.types = Some("dcim.device,dcim.site".into());
        input.limit = Some(10);
        let validated = input.validate().unwrap();
        assert_eq!(validated.inventory.query, "server");
        assert_eq!(validated.inventory.types.len(), 2);
        assert_eq!(validated.limit(), 10);

        let mut input = query();
        input.types = Some("device".into());
        assert!(input.validate().is_err());
        let mut input = query();
        input.limit = Some(MAX_INVENTORY_SEARCH_LIMIT + 1);
        assert!(input.validate().is_err());
        let mut input = query();
        input.filters = Some(r#"[{"field":"name","op":"eq","value":{}}]"#.into());
        assert!(input.validate().is_err());
    }
}
