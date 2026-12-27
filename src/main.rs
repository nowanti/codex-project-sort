mod core;
mod platform;
#[cfg(test)]
mod tests;

use crate::core::events::active_since;
use crate::core::model::default_codex_home;
use crate::core::watcher::collect_once;

fn parse_i64_flag(args: &[String], flag: &str) -> i64 {
    args.windows(2)
        .find(|w| w[0] == flag)
        .and_then(|w| w[1].parse::<i64>().ok())
        .unwrap_or(0)
}

fn main() {
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }

    let args: Vec<String> = std::env::args().collect();

    #[cfg(target_os = "macos")]
    if args.iter().any(|a| a == "--hold-pipe") {
        platform::macos::pipe_process::run_pipe_keeper();
        return;
    }

    if args.iter().any(|a| a == "--busy") {
        let since = args
            .last()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        match active_since(since, &default_codex_home()) {
            Ok(busy) => println!("{}", if busy { 1 } else { 0 }),
            Err(err) => {
                eprintln!("{err}");
                std::process::exit(1);
            }
        }
        return;
    }

    if args.iter().any(|a| a == "--once") {
        let since = parse_i64_flag(&args, "--since");
        match collect_once(&default_codex_home(), since, 12) {
            Ok(snap) => {
                println!(
                    "{}",
                    serde_json::to_string(&snap).unwrap_or_else(|_| "{}".to_string())
                );
            }
            Err(err) => {
                eprintln!("{err}");
                std::process::exit(1);
            }
        }
        return;
    }

    #[cfg(target_os = "macos")]
    {
        if args.iter().any(|a| a == "--self-test-desktop") {
            match platform::macos::self_test::run_desktop_self_test() {
                Ok(()) => return,
                Err(err) => {
                    eprintln!("self-test failed: {err}");
                    std::process::exit(1);
                }
            }
        }
        platform::macos::ui::run_app();
    }

    #[cfg(not(target_os = "macos"))]
    {
        eprintln!("This build currently provides the macOS native shell; Windows shell is planned for phase 2.");
        std::process::exit(1);
    }
}
