// Prevents an extra console window on Windows in release.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    // `--notify` posts one banner and exits without starting Tauri. It must be on THIS binary:
    // macOS grants
    // notification permission only to the bundle's main executable.
    // Keep it before `run()`: it must not open the database, bind the live bridge or show a second
    // window.
    #[cfg(target_os = "macos")]
    {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if args.iter().any(|a| a == "--notify") {
            let value = |flag: &str| {
                args.iter()
                    .position(|a| a == flag)
                    .and_then(|i| args.get(i + 1))
                    .map(String::as_str)
                    .unwrap_or("")
            };
            let posted = cxtasks_lib::notify_macos::post_and_wait(
                value("--task-id"),
                value("--title"),
                value("--body"),
            );
            // The exit status is the caller's answer: non-zero is what sends it
            // to the osascript fallback rather than posting nothing at all.
            std::process::exit(if posted { 0 } else { 1 });
        }
    }

    cxtasks_lib::run()
}
