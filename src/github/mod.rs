//! GitHub: its API, the GitHub CLI's login, and the current repository.

#[cfg(test)]
pub mod fake;
pub mod gh;
pub mod http;
pub mod proxy;
pub mod repository;
pub mod sanitize;
