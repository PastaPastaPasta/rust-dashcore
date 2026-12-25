//! Validation functionality for the Dash SPV client.

mod block;
mod filter;
#[cfg(test)]
mod header;

pub use block::BlockValidator;
pub use filter::{FilterValidationInput, FilterValidator};
#[cfg(test)]
pub use header::BlockHeaderValidator;

use crate::error::ValidationResult;

pub trait Validator<T> {
    fn validate(&self, data: T) -> ValidationResult<()>;
}
