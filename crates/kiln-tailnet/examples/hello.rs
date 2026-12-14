//! Puts a device on your tailnet that answers `hello` over HTTPS, to try the embedded node alone:
//!
//! ```sh
//! cargo run -p kiln-tailnet --features tailscale --example hello -- /tmp/hello-state kiln-hello
//! ```
//!
//! Prints the sign-in link (or set `TS_AUTHKEY`), then `https://kiln-hello.<tailnet>.ts.net`.
//! Ctrl-C takes the device off the tailnet.

use kiln_tailnet::{AuthKey, Config, Status, TailnetListener};

/// The caller's tailnet address.
#[derive(Clone, Copy)]
struct Caller(std::net::SocketAddr);

impl axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, TailnetListener>>
    for Caller
{
    fn connect_info(stream: axum::serve::IncomingStream<'_, TailnetListener>) -> Self {
        Caller(*stream.remote_addr())
    }
}

#[tokio::main]
async fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let dir = args.next().ok_or("usage: hello <state dir> [hostname]")?;
    let hostname = args.next().unwrap_or_else(|| "kiln-hello".into());
    let node = kiln_tailnet::embedded()
        .start(Config {
            dir: dir.into(),
            hostname,
            auth_key: std::env::var("TS_AUTHKEY")
                .ok()
                .and_then(|k| AuthKey::new(&k)),
            control_url: None,
        })
        .await?;
    let mut status = node.status();
    let watcher = tokio::spawn(async move {
        loop {
            println!("status: {:?}", *status.borrow_and_update());
            if status.changed().await.is_err() {
                return;
            }
        }
    });
    let listener = node.listen_tls(443).await?;
    if let Status::Running { dns_name, .. } = &*node.status().borrow() {
        println!("serving https://{dns_name}/");
    }
    let app = axum::Router::new().route(
        "/",
        axum::routing::get(
            |axum::extract::ConnectInfo(Caller(from)): axum::extract::ConnectInfo<Caller>| async move {
                format!("hello, {from}\n")
            },
        ),
    );
    tokio::select! {
        served = axum::serve(listener, app.into_make_service_with_connect_info::<Caller>()) => {
            served.map_err(|e| e.to_string())?;
        }
        _ = tokio::signal::ctrl_c() => {}
    }
    node.close().await;
    watcher.abort();
    Ok(())
}
