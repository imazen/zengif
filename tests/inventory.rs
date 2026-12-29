//! Consolidated structural-inventory integration tests for zengif.

#[cfg(feature = "inventory")]
mod common;

#[cfg(feature = "inventory")]
#[path = "inventory/conformance.rs"]
mod conformance;

#[cfg(feature = "inventory")]
#[path = "inventory/review.rs"]
mod review;

#[cfg(feature = "inventory")]
#[path = "inventory/review_r2.rs"]
mod review_r2;

#[cfg(feature = "inventory")]
#[path = "inventory/review_r4.rs"]
mod review_r4;

#[cfg(feature = "inventory")]
#[path = "inventory/oracle.rs"]
mod oracle;

#[cfg(feature = "std")]
#[path = "inventory/feature.rs"]
mod feature;
