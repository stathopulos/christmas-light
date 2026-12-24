//! Generators and contracts shared by the property tests in both Cargo workspaces.
//!
//! - [`newer`]: a bulb that plays something only a later version knows
//! - [`strategies`]: valid (and deliberately invalid) values of every `bulb-core` protocol type
//! - [`text`]: text command lines paired with the [`bulb_core::Command`] they must parse to
//! - [`sim`]: operations on a `VirtualBulb` and the invariants that hold after any of them
//! - [`fixtures`]: bytes and JSON from earlier versions, which later ones must still understand
//!
//! Add a new command, field or mode here first. Every crate's tests then cover it.

pub mod fixtures;
pub mod newer;
pub mod sim;
pub mod strategies;
pub mod text;

use proptest::test_runner::{Config, FileFailurePersistence};

/// Settings for every property test. `PROPTEST_CASES` overrides the number of cases.
///
/// Failing seeds are saved in a `.regressions` file next to the test and replayed on later runs.
pub fn config() -> Config {
    Config {
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource("regressions"))),
        max_shrink_iters: 10_000,
        ..Config::default()
    }
}

/// A quarter of the usual cases, for tests that touch the disk or simulate a whole board.
pub fn slow_config() -> Config {
    let config = config();
    Config {
        cases: (config.cases / 4).max(1),
        ..config
    }
}
