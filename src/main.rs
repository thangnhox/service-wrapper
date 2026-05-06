use libc;
use nix::sys::signal::{self, Signal};
use nix::sys::wait::{waitpid, WaitStatus};
use nix::unistd::Pid;
use signal_hook::consts::signal::*;
use signal_hook::iterator::Signals;
use std::env;
use std::os::unix::process::CommandExt;
use std::process::{Command, exit};
use std::thread;

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!("Usage: {} <program> [args...]", args[0]);
        exit(1);
    }

    // 1. Register as a child subreaper.
    // This makes sure that any orphaned child processes (descendants) are re-parented 
    // to this wrapper instead of PID 1, allowing us to wait on and reap them.
    unsafe {
        if libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) != 0 {
            eprintln!("Warning: Failed to set child subreaper");
        }
    }

    // 2. Spawn the target program in a new Process Group.
    let child = Command::new(&args[1])
        .args(&args[2..])
        // process_group(0) sets the child's PGID to its own PID.
        // This isolates the child and its descendants, letting us kill them all at once.
        .process_group(0)
        .spawn()
        .unwrap_or_else(|e| {
            eprintln!("Failed to spawn {}: {}", args[1], e);
            exit(1);
        });

    let child_pid = Pid::from_raw(child.id() as i32);
    
    // A negative PID in Unix kill() sends the signal to the entire process group.
    let child_pgid = Pid::from_raw(-child_pid.as_raw()); 

    // 3. Setup signal handling in a separate background thread.
    let mut signals = Signals::new(&[SIGTERM, SIGINT, SIGQUIT])
        .expect("Failed to setup signals");
        
    thread::spawn(move || {
        for sig in signals.forever() {
            let nix_sig = match sig {
                SIGTERM => Signal::SIGTERM,
                SIGINT => Signal::SIGINT,
                SIGQUIT => Signal::SIGQUIT,
                _ => Signal::SIGTERM,
            };
            eprintln!("Wrapper received signal {}. Terminating process group...", sig);
            
            // Forward the received signal to the entire process group
            let _ = signal::kill(child_pgid, nix_sig);
        }
    });

    // 4. The Reaper Loop
    let mut main_exit_code: i32 = 0;
    let mut main_child_exited = false;

    loop {
        // waitpid(None, ...) waits for ANY child process (the main child or any adopted orphans)
        match waitpid(None, None) {
            Ok(WaitStatus::Exited(pid, status)) => {
                if pid == child_pid {
                    main_child_exited = true;
                    main_exit_code = status;
                }
            }
            Ok(WaitStatus::Signaled(pid, sig, _)) => {
                if pid == child_pid {
                    main_child_exited = true;
                    // Standard bash-like exit code for processes terminated by signals
                    main_exit_code = 128 + sig as i32;
                }
            }
            Err(nix::errno::Errno::ECHILD) => {
                // ECHILD means there are absolutely no more children to wait for.
                // All orphans have successfully died and been reaped.
                break;
            }
            Err(e) => {
                // Ignore EINTR, which just means our waitpid was interrupted by a signal
                if e != nix::errno::Errno::EINTR {
                    eprintln!("waitpid error: {}", e);
                    break;
                }
            }
            _ => {
                // Ignored (e.g., Stopped/Continued states)
            }
        }

        // If the main process exits naturally, terminate any orphans left behind
        if main_child_exited {
            let _ = signal::kill(child_pgid, Signal::SIGTERM);
            // Reset the flag so we don't continuously send SIGTERM in the loop
            // while we are waiting for the remaining orphans to finish exiting.
            main_child_exited = false;
        }
    }

    // Exit with the exact code the main wrapped program exited with
    exit(main_exit_code);
}
