use clap::Parser;

fn main() -> anyhow::Result<()> {
    // Like T3's `fixPath`: take PATH etc. from the user's login shell. First, while this is the
    // only thread.
    // SAFETY: no other thread exists yet (the tokio runtime is built below).
    let shell_env = unsafe { kiln_server::login_shell::hydrate_process_environment() };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    kiln_server::login_shell::log_outcome(&shell_env);
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(kiln_server::cli::run(kiln_server::cli::Cli::parse()))
}
