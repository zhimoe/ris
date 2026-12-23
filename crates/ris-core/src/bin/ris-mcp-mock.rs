#[tokio::main]
async fn main() {
    if let Err(e) = ris_core::mcp::mock_server::run_stdio().await {
        eprintln!("ris-mcp-mock: {e}");
        std::process::exit(1);
    }
}
