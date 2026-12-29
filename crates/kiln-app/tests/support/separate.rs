//! `kiln --separate-server` in tests: a real `kiln-server`, the one built beside `kiln`.

use std::path::Path;

use kiln_app::host::SeparateServer;
use kiln_server::control;

/// How the app starts it. `cargo test --workspace` builds the program; `cargo test -p kiln-app`
/// uses what is there.
pub fn server(stop_on_quit: bool) -> SeparateServer {
    let program = Path::new(env!("CARGO_BIN_EXE_kiln")).with_file_name("kiln-server");
    assert!(program.exists(), "run `cargo build -p kiln-server` first");
    SeparateServer {
        program,
        build: kiln_build::Build::this().clone(),
        env: None,
        stop_on_quit,
    }
}

/// Stops whatever server a home still has at the end of a test, passed or failed.
pub struct StopsServer<'a>(pub &'a Path);

impl Drop for StopsServer<'_> {
    fn drop(&mut self) {
        let home = self.0.to_path_buf();
        // Its own thread: the test's runtime is busy with this one.
        let stop = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let _ = control::request(&home, &control::Request::Stop).await;
                for _ in 0..400 {
                    if matches!(kiln_server::home_lock::in_use(&home), Ok(None)) {
                        return;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            });
        });
        let _ = stop.join();
    }
}
