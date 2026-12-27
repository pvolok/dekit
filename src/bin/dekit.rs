use std::time::Duration;

fn main() {
  let reopen = lib::dekit::main::before_threads();
  let runtime = tokio::runtime::Runtime::new().expect("a runtime starts");
  let code = runtime.block_on(lib::dekit::main::dekit_main(reopen));
  // Not for long: a file call can block for good (a log on a mount that is
  // gone), and nothing would end this process then.
  runtime.shutdown_timeout(Duration::from_secs(1));
  std::process::exit(code);
}
