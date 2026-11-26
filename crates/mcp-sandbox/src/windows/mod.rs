//! Windows-only concrete implementation. Nothing in this module tree is
//! compiled on any other platform (`mcp-sandbox`'s own top-level
//! `#[cfg(windows)] mod windows;` gates the whole tree).

pub(crate) mod appcontainer;
pub(crate) mod attribute_list;
pub(crate) mod identity;
pub(crate) mod job;
pub(crate) mod spawn;
