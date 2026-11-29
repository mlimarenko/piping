//! Application error vocabulary and SQLx error classification.
pub mod app_error;

pub use app_error::{
    AppError, DeleteBlockedDetails, DeleteBlockedExample, DeleteBlockedGroup, classify_sqlx_error,
    classify_sqlx_error_owned, classify_sqlx_nowait_error, normalize_database_error,
};
