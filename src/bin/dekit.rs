#[tokio::main]
async fn main() {
  let code = lib::dekit::main::dekit_main().await;
  if code != 0 {
    std::process::exit(code);
  }
}
