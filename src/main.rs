#[tokio::main]
async fn main() {
    let code = arbiter::cli::run_cli().await;
    std::process::exit(code);
}
