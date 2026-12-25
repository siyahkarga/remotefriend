//! Terminal host (alternative to the desktop app): for servers, SSH sessions and scripts.

use anyhow::Result;

fn main() -> Result<()> {
    remote_friend_host::init_logging();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("remote-friend-host [--new-password] [--forget-devices]");
        println!("  --new-password    renew the saved password (the old one stops working)");
        println!("  --forget-devices  forget all permanently allowed devices");
        println!();
        println!("Prefer the desktop app (RemoteFriends) unless you need a terminal.");
        return Ok(());
    }
    if args.iter().any(|a| a == "--forget-devices") {
        println!(
            "{} trusted device(s) removed; they will need approval again.",
            remote_friend_host::forget_devices()
        );
        return Ok(());
    }
    let opts = remote_friend_host::RunOptions { new_password: args.iter().any(|a| a == "--new-password"), terminal: true };
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    // macOS answers questions about the keyboard layout only on the main thread, while its run
    // loop runs; the host itself works in the background there.
    #[cfg(target_os = "macos")]
    {
        std::thread::spawn(move || {
            let code = match rt.block_on(remote_friend_host::run(opts)) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("Error: {e:?}");
                    1
                }
            };
            std::process::exit(code);
        });
        loop {
            objc2_core_foundation::CFRunLoop::run();
            // Returns only when there is nothing to wait for (yet).
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    #[cfg(not(target_os = "macos"))]
    rt.block_on(remote_friend_host::run(opts))
}
