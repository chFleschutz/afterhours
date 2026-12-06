//! Picks the next issue: a pure function from the milestone's issues to the ready list in
//! pick order (most issues blocked first, then the lowest number), including the rules for
//! stacking on a branch that waits for the owner.
//!
//! Planned: no I/O here, so every rule is a unit test. Design doc: "Picking issues".
