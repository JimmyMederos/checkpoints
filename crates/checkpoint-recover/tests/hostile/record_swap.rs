//! Real filesystem phases for the record race; no reader verdict is injected.

use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Phase {
    Parked,
    Symlink,
    Honest,
    Racing,
}

pub(super) struct RecordSwap {
    advance: Option<mpsc::Sender<()>>,
    phases: mpsc::Receiver<Phase>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<io::Result<usize>>>,
}

// The guard exists before the first rename. Every return/unwind restores the
// fixture, including a reader panic while the writer waits for an advance.
struct Fixture {
    real: PathBuf,
    parked: PathBuf,
    sentinel: PathBuf,
    is_parked: bool,
}

impl Fixture {
    fn park(&mut self) -> io::Result<()> {
        std::fs::rename(&self.real, &self.parked)?;
        self.is_parked = true;
        Ok(())
    }

    fn plant(&self) -> io::Result<()> {
        std::os::unix::fs::symlink(&self.sentinel, &self.real)
    }

    fn restore(&mut self) -> io::Result<()> {
        if self.is_parked {
            match std::fs::remove_file(&self.real) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
            std::fs::rename(&self.parked, &self.real)?;
            self.is_parked = false;
        }
        Ok(())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Err(err) = self.restore() {
            eprintln!("record race fixture cleanup failed: {err}");
        }
    }
}

impl RecordSwap {
    pub(super) fn spawn(real: PathBuf, sentinel: PathBuf) -> Self {
        // This name deliberately has no .json suffix: it must not mask an
        // unsafe read of the planted symlink with an unrelated ID refusal.
        let parked = real.with_file_name("parked-record");
        let (advance, commands) = mpsc::channel();
        let (events, phases) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let mut fixture = Fixture {
                real,
                parked,
                sentinel,
                is_parked: false,
            };
            fixture.park()?;
            if events.send(Phase::Parked).is_err() || commands.recv().is_err() {
                fixture.restore()?;
                return Ok(0);
            }
            fixture.plant()?;
            if events.send(Phase::Symlink).is_err() || commands.recv().is_err() {
                fixture.restore()?;
                return Ok(0);
            }
            fixture.restore()?;
            if events.send(Phase::Honest).is_err() || commands.recv().is_err() {
                return Ok(0);
            }
            let mut cycles = 0;
            while !flag.load(Ordering::Acquire) {
                fixture.park()?;
                fixture.plant()?;
                fixture.restore()?;
                cycles += 1;
                if cycles == 1 && events.send(Phase::Racing).is_err() {
                    break;
                }
            }
            fixture.restore()?;
            Ok(cycles)
        });
        Self {
            advance: Some(advance),
            phases,
            stop,
            handle: Some(handle),
        }
    }

    pub(super) fn wait(&self, phase: Phase) {
        assert_eq!(
            self.phases.recv_timeout(Duration::from_secs(30)),
            Ok(phase),
            "record writer did not reach {phase:?}"
        );
    }

    pub(super) fn advance(&self) {
        self.advance.as_ref().unwrap().send(()).unwrap();
    }

    pub(super) fn finish(mut self) -> usize {
        self.stop.store(true, Ordering::Release);
        self.advance.take();
        self.handle
            .take()
            .unwrap()
            .join()
            .expect("record writer panicked")
            .expect("record writer filesystem operation failed")
    }
}

impl Drop for RecordSwap {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Disconnect BEFORE join: a panic in a held phase must release recv.
        self.advance.take();
        if let Some(handle) = self.handle.take() {
            match handle.join() {
                Ok(Ok(_)) => {}
                result => eprintln!("record writer failed during cleanup: {result:?}"),
            }
        }
    }
}
