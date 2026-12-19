/// The keeper is dispatched before the tokio runtime exists. It is a
/// synchronous, single-threaded process that owns every wait status in its
/// tree (see `hrafnar::keeper`), so it must never share a process with tokio's
/// child reaper or with `hrafnar`'s signal supervisor.
fn main() -> std::process::ExitCode {
    if std::env::args_os().nth(1).as_deref() == Some(hrafnar::keeper::ARG.as_ref()) {
        std::process::exit(hrafnar::keeper::main());
    }
    // The far end of `-H`: threads only, and no runtime to share a process
    // with the command it starts.
    if std::env::args_os().nth(1).as_deref() == Some(hrafnar::remote::SERVE_ARG.as_ref()) {
        std::process::exit(hrafnar::remote::serve::main());
    }
    // All before any other thread exists: two change the environment, the
    // last the signal mask threads inherit.
    hrafnar::broker::capture_relay_context();
    hrafnar::remote::capture_served();
    hrafnar::process::own_signals();
    hrafnar::out::init();
    let _flush = hrafnar::out::FlushOnPanic;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build();
    match runtime {
        Ok(runtime) => runtime.block_on(hrafnar::app::run()).into(),
        Err(e) => {
            hrafnar::errln!("{}", hrafnar::exit::error_text(&e.into()));
            hrafnar::exit::CommandExit::Failed.into()
        }
    }
}
