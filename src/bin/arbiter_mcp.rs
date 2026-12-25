#[tokio::main]
async fn main() {
    arbiter::mcp_server::run_mcp_stdio().await;
}
