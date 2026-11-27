//! Windows-only concrete implementation. Nothing in this module tree is
//! compiled on any other platform (`mcp-sandbox`'s own top-level
//! `#[cfg(windows)] mod windows;` gates the whole tree).

pub(crate) mod acl_lifecycle;
pub(crate) mod acl_mutate;
pub(crate) mod acl_rights;
pub(crate) mod appcontainer;
pub(crate) mod attribute_list;
pub(crate) mod dpapi;
pub(crate) mod identity;
pub(crate) mod identity_registry;
pub(crate) mod job;
pub(crate) mod journal;
pub(crate) mod lifecycle_lock;
pub(crate) mod lifecycle_transitions;
pub(crate) mod spawn;
pub(crate) mod trusted_execution;
pub(crate) mod trusted_head;
pub(crate) mod trusted_location;
pub(crate) mod trusted_paths;
