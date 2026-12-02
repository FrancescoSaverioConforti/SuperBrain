// M8.5: this file must NOT compile. It is compiled as a standalone
// external crate by `trybuild` (see
// tests/service_not_externally_reachable.rs), proving the compiler
// itself refuses the raw-protocol bypass this fixture attempts:
// reaching McpConnection::service() from outside mcp-client.
fn main() {
    let conn: Option<mcp_client::McpConnection> = None;
    if let Some(conn) = conn {
        let _ = conn.service();
    }
}
