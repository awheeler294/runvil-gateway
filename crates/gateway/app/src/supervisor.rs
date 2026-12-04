//! The supervisor is the process an ordinary launch runs. It runs the serving
//! gateway as its `--supervised` child, copying the child's output to its own
//! and exiting with the child's code. It holds the launch lock for its whole
//! lifetime.
//!
//! The supervisor does not start the logging system, the child gateway process
//! owns the log file.
//!
//! Only the supervisor receives a terminal's Ctrl-C: the child is detached
//! from the terminal, and the supervisor stops it by closing its stdin, which
//! trips the child's watchdog into a graceful stop.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, ExitCode, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use gateway::{AppOptions, HandoffSalt, RESTART_REQUESTED};
use gateway_api_discovery::{GatewayDiscoveryFile, LaunchLock};

/// How long a launched child has to publish its discovery file.
const PUBLICATION_TIMEOUT: Duration = Duration::from_secs(30);

/// How often a launching child is checked for publication or exit.
const PUBLICATION_POLL: Duration = Duration::from_millis(25);

/// The launches one restart may make before the supervisor gives up.
const MAX_RESTART_LAUNCHES: u32 = 5;

/// The wait before a restart's second launch; it doubles for each launch after.
const BASE_BACKOFF_TIMEOUT: Duration = Duration::from_millis(250);

/// Windows' `CREATE_NO_WINDOW` process creation flag: the child gets no
/// console, so it neither receives the terminal's Ctrl-C nor opens a console
/// window of its own.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Supervisor entry point: starts and manages the child gateway process,
/// returning the process exit code when it ends. Holds the launch lock while
/// the gateway process is running, so another launch attempt attaches to the
/// live child instead of launching a new gateway.
pub(crate) fn run(options: &AppOptions, _launch_lock: LaunchLock) -> ExitCode {
    let Some(run_dir) = options.serve.resolved_run_dir() else {
        eprintln!("error: no user profile directory for the gateway's run directory");
        return ExitCode::FAILURE;
    };

    // One salt for the supervisor's lifetime: the `/auth` cookie a child
    // mints stays valid in every child after it.
    let handoff_salt = HandoffSalt::generate();

    let interrupt = Arc::new(Interrupt::default());
    install_ctrl_c_handler(Arc::clone(&interrupt));

    let mut browser = options.serve.browser;

    // The port the last child published. Every relaunch asks for it, so a
    // restart keeps the Settings URL; the first child binds as configured.
    let mut preferred_port = None;

    // Launches made for the pending restart: 0 on the first boot and while
    // a child serves.
    let mut restart_launch_count = 0;

    loop {
        let child_options = {
            let mut child_options = options.clone();
            child_options.serve = child_options
                .serve
                .with_browser(browser)
                .with_preferred_port(preferred_port);
            child_options
        };

        let mut child =
            match SupervisedChild::spawn(&child_options, &run_dir, &interrupt, handoff_salt) {
                Ok(child) => child,
                Err(error) => {
                    eprintln!("error: could not start the gateway: {error}");
                    return ExitCode::FAILURE;
                }
            };

        // Only the first launch opens the browser (or not), subsequent restarts never should.
        browser = false;

        // The failed launch's exit code: the supervisor's own exit code, and
        // the raw code a rollback records. A child stopped by the supervisor
        // or by a signal has no raw code.
        let (publication_result, failed_exit) = match child.await_publication() {
            Ok(Launch::Published(port)) => {
                preferred_port = Some(port);

                match child.wait_for_exit() {
                    Ok(status) if status.code() == Some(i32::from(RESTART_REQUESTED)) => {
                        // A Ctrl-C during the restart stops it instead.
                        if interrupt.is_requested() {
                            return ExitCode::SUCCESS;
                        }

                        restart_launch_count = 1;
                        continue;
                    }

                    Ok(status) => return exit_code(status),

                    Err(error) => {
                        eprintln!("error: could not wait for the gateway: {error}");
                        return ExitCode::FAILURE;
                    }
                }
            }

            // A child that exits 0 before publishing handed off to a Gateway
            // it found serving; the supervisor ends with it.
            Ok(Launch::Exited(status)) if status.success() => return ExitCode::SUCCESS,

            Ok(Launch::Exited(status)) => (exit_code(status), status.code()),

            Ok(Launch::TimedOut) => {
                eprintln!(
                    "error: the gateway published no connection within {PUBLICATION_TIMEOUT:?}; stopping it"
                );
                child.kill();
                (ExitCode::FAILURE, None)
            }

            Err(error) => {
                eprintln!("error: could not watch the gateway start: {error}");
                child.kill();
                (ExitCode::FAILURE, None)
            }
        };

        // A failed first boot is never retried. A failed restart launch is,
        // until the restart has used all its launches.
        if restart_launch_count == 0 || restart_launch_count >= MAX_RESTART_LAUNCHES {
            return publication_result;
        }

        // A restart that carries an applied change rolls back on its first
        // failed launch: the config that booted returns, and the change is
        // pending again. The `.prev` copies are gone afterwards, so a later
        // failure finds nothing to restore. The record of why is captured
        // now, before the next child rotates the failed one's log away.
        match gateway::roll_back_config(options.serve.config_path.clone()) {
            Ok(true) => {
                eprintln!(
                    "warning: the gateway did not start on the applied config; restored the previous config and left the change pending"
                );

                if let Err(error) =
                    gateway::RestartFailure::capture(&run_dir, failed_exit).write_to(&run_dir)
                {
                    eprintln!("error: could not record the restart failure: {error}");
                }
            }

            Ok(false) => {}
            Err(error) => eprintln!("error: could not restore the previous config: {error}"),
        }

        // A Ctrl-C ends a failing restart, after its rollback, instead of
        // relaunching.
        if interrupt.is_requested() {
            return publication_result;
        }

        std::thread::sleep(backoff(restart_launch_count));

        if interrupt.is_requested() {
            return publication_result;
        }

        restart_launch_count += 1;
    }
}

/// The wait after a restart's `failed`-th launch fails: 250 ms, then
/// doubling.
fn backoff(failed: u32) -> Duration {
    BASE_BACKOFF_TIMEOUT * 2u32.pow(failed - 1)
}

/// What a launched child did first.
enum Launch {
    /// It published its discovery file on this port and is serving.
    Published(u16),

    /// It exited before publishing.
    Exited(ExitStatus),

    /// It published nothing within the timeout and is still running.
    TimedOut,
}

/// A running child Gateway and the threads forwarding its output. Its stdin
/// is held by the [`Interrupt`].
struct SupervisedChild<'a> {
    process: Child,

    forwarders: Vec<JoinHandle<()>>,

    run_dir: &'a PathBuf,
}

impl<'a> SupervisedChild<'a> {
    fn spawn(
        options: &AppOptions,
        run_dir: &'a PathBuf,
        interrupt: &Interrupt,
        handoff_salt: HandoffSalt,
    ) -> std::io::Result<Self> {
        let mut process = build_child_command(options).spawn()?;

        let mut stdin = process.stdin.take();

        // The child reads its handoff salt first; every child gets the same
        // one, so a restart keeps the Settings page signed in.
        if let Some(pipe) = stdin.as_mut()
            && let Err(error) = handoff_salt.write_line(pipe)
        {
            eprintln!("warning: could not send the gateway its handoff salt: {error}");
        }

        interrupt.hold(stdin);

        let forwarders = [
            process
                .stdout
                .take()
                .map(|pipe| OutputStream::Stdout.forward(pipe)),
            process
                .stderr
                .take()
                .map(|pipe| OutputStream::Stderr.forward(pipe)),
        ]
        .into_iter()
        .flatten()
        .collect();

        Ok(Self {
            process,
            forwarders,
            run_dir,
        })
    }

    /// Waits until the child publishes its discovery file, exits, or runs
    /// out of time.
    fn await_publication(&mut self) -> std::io::Result<Launch> {
        let deadline = Instant::now() + PUBLICATION_TIMEOUT;

        loop {
            // Publication is checked first: a child that served and then
            // exited to restart has left its record, so it reads as
            // published even when it exited between two polls.
            if let Ok(Some(file)) = GatewayDiscoveryFile::read(self.run_dir)
                && file.pid == self.process.id()
            {
                return Ok(Launch::Published(file.port));
            }

            // Checks if the process has already exited
            if self.process.try_wait()?.is_some() {
                return self.wait_for_exit().map(Launch::Exited);
            }

            if Instant::now() >= deadline {
                return Ok(Launch::TimedOut);
            }

            std::thread::sleep(PUBLICATION_POLL);
        }
    }

    /// Waits for the child to exit and for its last output to be forwarded.
    fn wait_for_exit(&mut self) -> std::io::Result<ExitStatus> {
        let status = self.process.wait();

        // The pipes close when the child exits; joining flushes its last lines.
        for forwarder in self.forwarders.drain(..) {
            let _ = forwarder.join();
        }

        status
    }

    /// Stops the child and waits for it.
    fn kill(&mut self) {
        let _ = self.process.kill();
        let _ = self.wait_for_exit();
    }
}

/// Builds the command to launch the child Gateway: this binary with `--supervised`
/// flag set, passing currently set app options on to the child.
fn build_child_command(options: &AppOptions) -> Command {
    // A missing executable path makes `spawn` fail with a clear error.
    let exe = std::env::current_exe().unwrap_or_else(|_| "runvil-gateway".into());
    let mut command = Command::new(exe);

    command.arg("--supervised");

    if !options.tray {
        command.arg("--no-tray");
    }

    // Already resolved against RUNVIL_GATEWAY_CONFIG, so the child needs no
    // second lookup.
    if let Some(config) = &options.serve.config_path {
        command.arg("--config").arg(config);
    }

    if let Some(profile) = &options.serve.profile {
        command.arg("--profile").arg(profile.as_str());
    }

    if options.serve.browser {
        command.arg("--browser");
    }

    if let Some(port) = options.serve.preferred_port {
        command.arg("--preferred-port").arg(port.to_string());
    }

    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // Detached from the terminal, so only the supervisor receives Ctrl-C.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }

    command
}

/// A stop requested with Ctrl-C, shared by the supervisor's loop and its
/// Ctrl-C handler.
#[derive(Default)]
struct Interrupt {
    requested: AtomicBool,

    // The current child's stdin, held for the child's lifetime: the child's
    // watchdog stops it gracefully when the pipe closes.
    child_stdin: Mutex<Option<ChildStdin>>,
}

impl Interrupt {
    /// Whether a stop was requested; the supervisor launches no child after.
    fn is_requested(&self) -> bool {
        self.requested.load(Ordering::SeqCst)
    }

    /// Holds a new child's stdin, or closes it at once when a stop was
    /// already requested.
    fn hold(&self, stdin: Option<ChildStdin>) {
        let mut slot = self
            .child_stdin
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        *slot = stdin;

        // Checked under the lock, after the flag `request` sets before
        // taking it: whichever runs second closes the stdin.
        if self.is_requested() {
            slot.take();
        }
    }

    /// Requests the stop and closes the current child's stdin.
    fn request(&self) {
        self.requested.store(true, Ordering::SeqCst);

        self.child_stdin
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }
}

/// Handles Ctrl-C on its own thread by requesting a graceful stop. When the
/// handler cannot be installed, Ctrl-C keeps its default and ends the
/// supervisor, whose closed stdin still stops the child.
fn install_ctrl_c_handler(interrupt: Arc<Interrupt>) {
    let spawned = std::thread::Builder::new()
        .name("supervisor-ctrl-c".to_string())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    eprintln!("warning: could not handle Ctrl-C: {error}");
                    return;
                }
            };

            runtime.block_on(async {
                if let Err(error) = tokio::signal::ctrl_c().await {
                    eprintln!("warning: could not handle Ctrl-C: {error}");
                    return;
                }

                eprintln!("stopping the gateway");
                interrupt.request();
            });
        });

    if let Err(error) = spawned {
        eprintln!("warning: could not handle Ctrl-C: {error}");
    }
}

/// Control forwarding of the child's output to the supervisor
#[derive(Clone, Copy)]
enum OutputStream {
    Stdout,
    Stderr,
}

impl OutputStream {
    /// Copies every line from one of the child's pipes to the matching stream
    /// of this process, as bytes, so output that is not UTF-8 passes through.
    fn forward(self, pipe: impl Read + Send + 'static) -> JoinHandle<()> {
        std::thread::spawn(move || {
            for line in BufReader::new(pipe).split(b'\n') {
                let Ok(mut line) = line else { break };
                line.push(b'\n');

                let _ = match self {
                    OutputStream::Stdout => std::io::stdout().write_all(&line),
                    OutputStream::Stderr => std::io::stderr().write_all(&line),
                };
            }
        })
    }
}

/// Builds the supervisor's exit code from the child's `ExitStatus`:
/// the child processes i16 `ExitStatus::code` is translated to a u8 `ExitCode`,
/// or `ExitCode::FAILURE` for a code outside the range of u8.
fn exit_code(status: ExitStatus) -> ExitCode {
    status
        .code()
        .and_then(|code| u8::try_from(code).ok())
        .map_or(ExitCode::FAILURE, ExitCode::from)
}

#[cfg(test)]
#[path = "supervisor-tests.rs"]
mod tests;
