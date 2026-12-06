//! GitHub access: the milestone's issues, "Blocked by" relations, labels, linked PRs and CI
//! status, plus the few writes the driver makes itself (merge, update branch).
//!
//! Planned: a trait the pipeline depends on, a real implementation (GraphQL and REST with
//! the token from `gh auth token`) and an in-memory fake for tests.
//! Design doc: "Picking issues", "Merging".
