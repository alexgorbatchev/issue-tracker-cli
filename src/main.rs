use cli_command_kit::Mode;
use issue_tracker_cli::{
    cancel::Cancel,
    cli::{Environment, run},
    process,
};
use std::{
    io::{stderr, stdin, stdout},
    process::ExitCode,
};

/// Cancel the run on an interrupt or a request to terminate. The handlers are in place on
/// return, before any work a signal could cut short.
fn cancel_on_signals(cancel: &Cancel) {
    let cancel = cancel.clone();
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let (Ok(mut interrupt), Ok(mut terminate)) = (
            signal(SignalKind::interrupt()),
            signal(SignalKind::terminate()),
        ) else {
            return;
        };
        tokio::spawn(async move {
            tokio::select! {
                _ = interrupt.recv() => cancel.cancel("interrupt signal received"),
                _ = terminate.recv() => cancel.cancel("terminated signal received"),
            }
        });
    }
    #[cfg(windows)]
    if let Ok(mut interrupt) = tokio::signal::windows::ctrl_c() {
        tokio::spawn(async move {
            if interrupt.recv().await.is_some() {
                cancel.cancel("interrupt signal received");
            }
        });
    }
}

fn main() -> ExitCode {
    // Building the runtime already needs what this puts right.
    process::prepare();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    match runtime {
        Ok(runtime) => {
            let code = runtime.block_on(execute());
            runtime.shutdown_background();
            code
        }
        Err(error) => {
            eprintln!("[ERROR] {error}");
            ExitCode::FAILURE
        }
    }
}

async fn execute() -> ExitCode {
    let cancel = Cancel::default();
    cancel_on_signals(&cancel);
    let args: Vec<_> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let environment = Environment {
        mode: Mode::from_env(),
        stdin: &mut stdin(),
        out: &mut stdout(),
        err: &mut stderr(),
        cancel,
        transport: None,
    };
    match run(&args, environment).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            #[cfg(unix)]
            if error.is_broken_pipe() {
                // End the way a program does whose reader went away.
                let _ =
                    signal_hook::low_level::emulate_default_handler(signal_hook::consts::SIGPIPE);
            }
            drop(error);
            ExitCode::FAILURE
        }
    }
}
