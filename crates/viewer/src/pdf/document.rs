use std::fs::File;
use std::io::{self, BufReader, BufWriter, Seek as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use super::wire::{self, Drawn, Opened, PageSize, Tile};
use super::{DRAW_PDF_PAGES, LONGEST_DRAW};
use crate::stage::load::{Stamp, open_regular};

const LONGEST_WAIT: Duration = Duration::from_secs(LONGEST_DRAW.as_secs() + 5);
const STOP_CHECK: Duration = Duration::from_millis(20);
const KEPT_VARIABLES: [&str; 3] = ["LD_LIBRARY_PATH", "LLVM_PROFILE_FILE", "SystemRoot"];

static PROGRAM: OnceLock<PathBuf> = OnceLock::new();

pub(super) fn use_program(program: PathBuf) {
    PROGRAM.get_or_init(|| program);
}

fn program() -> io::Result<PathBuf> {
    if let Some(program) = PROGRAM.get() {
        Ok(program.clone())
    } else if cfg!(target_os = "linux") {
        Ok(PathBuf::from("/proc/self/exe"))
    } else {
        std::env::current_exe()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    PasswordProtected,
    Damaged,
    TooLong,
    Failed,
    Stopped,
}

impl From<io::Error> for Refused {
    fn from(error: io::Error) -> Self {
        if error.kind() == io::ErrorKind::Interrupted {
            Self::Stopped
        } else {
            Self::Failed
        }
    }
}

struct Helper {
    child: Option<Child>,
    requests: BufWriter<ChildStdin>,
    expected: Sender<usize>,
    opened: Receiver<io::Result<Opened>>,
    drawn: Receiver<io::Result<Drawn>>,
    has_drawn: bool,
}

impl Drop for Helper {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _killed = child.kill();
            thread::spawn(move || child.wait());
        }
    }
}

fn command() -> io::Result<Command> {
    let mut command = Command::new(program()?);
    command
        .arg(DRAW_PDF_PAGES)
        .env_clear()
        .envs(KEPT_VARIABLES.iter().filter_map(|&name| {
            let value = std::env::var_os(name)?;
            Some((name, value))
        }))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    Ok(command)
}

fn wait<T>(answers: &Receiver<io::Result<T>>, stop: &AtomicBool) -> Result<T, Refused> {
    let deadline = Instant::now() + LONGEST_WAIT;
    loop {
        match answers.recv_timeout(STOP_CHECK) {
            Ok(answer) => return Ok(answer?),
            Err(RecvTimeoutError::Timeout) if stop.load(Ordering::Relaxed) => {
                return Err(Refused::Stopped);
            }
            Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
            Err(_) => return Err(Refused::Failed),
        }
    }
}

impl Helper {
    fn start(
        mut file: File,
        len: u64,
        stop: &AtomicBool,
    ) -> Result<(Self, Vec<PageSize>), Refused> {
        let mut child = command()?.spawn()?;
        let pipes = child.stdin.take().zip(child.stdout.take());
        let (requests, answers) = pipes.expect("both pipes were asked for");
        let (expected, sizes) = mpsc::channel::<usize>();
        let (tell_opened, opened) = mpsc::channel();
        let (tell_drawn, drawn) = mpsc::channel();
        thread::spawn(move || {
            let mut answers = BufReader::new(answers);
            tell_opened
                .send(wire::take_opened(&mut answers))
                .unwrap_or_default();
            for bytes in sizes {
                let answer = wire::take_drawn(&mut answers, bytes);
                if tell_drawn.send(answer).is_err() {
                    return;
                }
            }
        });
        let mut helper = Self {
            child: Some(child),
            requests: BufWriter::new(requests),
            expected,
            opened,
            drawn,
            has_drawn: false,
        };
        file.rewind()?;
        let stopped = || stop.load(Ordering::Relaxed);
        wire::put_document(&mut helper.requests, &mut file, len, stopped)?;
        match wait(&helper.opened, stop)? {
            Opened::Pages(pages) => Ok((helper, pages)),
            Opened::PasswordProtected => Err(Refused::PasswordProtected),
            Opened::Damaged => Err(Refused::Damaged),
            Opened::TooLong => Err(Refused::TooLong),
        }
    }

    fn draw(&mut self, tile: Tile, stop: &AtomicBool) -> Result<Drawn, Refused> {
        wire::put_tile(&mut self.requests, tile)?;
        self.expected
            .send(tile.bytes())
            .map_err(|_| Refused::Failed)?;
        let drawn = wait(&self.drawn, stop)?;
        self.has_drawn = true;
        Ok(drawn)
    }
}

pub(crate) struct Document {
    path: Arc<Path>,
    stamp: Stamp,
    pages: Vec<PageSize>,
    helper: Mutex<Option<Helper>>,
}

impl std::fmt::Debug for Document {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Document")
            .field("path", &self.path)
            .field("pages", &self.pages.len())
            .finish_non_exhaustive()
    }
}

impl PartialEq for Document {
    fn eq(&self, other: &Self) -> bool {
        self.path == other.path && self.stamp == other.stamp
    }
}

impl Document {
    pub(crate) fn open(
        path: &Path,
        file: File,
        stamp: Stamp,
        stop: &AtomicBool,
    ) -> Result<Self, Refused> {
        let (helper, pages) = Helper::start(file, stamp.len(), stop)?;
        Ok(Self {
            path: path.into(),
            stamp,
            pages,
            helper: Mutex::new(Some(helper)),
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn pages(&self) -> &[PageSize] {
        &self.pages
    }

    fn reopen(&self, stop: &AtomicBool) -> Result<Helper, Refused> {
        let (file, metadata) = open_regular(&self.path)?.ok_or(Refused::Failed)?;
        if Stamp::of(&metadata) != self.stamp {
            return Err(Refused::Failed);
        }
        let (helper, pages) = Helper::start(file, self.stamp.len(), stop)?;
        (pages == self.pages)
            .then_some(helper)
            .ok_or(Refused::Failed)
    }

    pub(crate) fn draw(&self, tile: Tile, stop: &AtomicBool) -> Result<Drawn, Refused> {
        let mut held = self.lock();
        let was_open = held.take();
        let mut helper = match was_open {
            Some(helper) => helper,
            None => self.reopen(stop)?,
        };
        let drawn = match helper.draw(tile, stop) {
            Err(Refused::Failed) if helper.has_drawn => {
                helper = self.reopen(stop)?;
                helper.draw(tile, stop)?
            }
            drawn => drawn?,
        };
        if !stop.load(Ordering::Relaxed) {
            *held = Some(helper);
        }
        Ok(drawn)
    }

    pub(crate) fn rest(&self) {
        *self.lock() = None;
    }

    fn lock(&self) -> MutexGuard<'_, Option<Helper>> {
        self.helper.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub(crate) fn first_page(
    path: &Path,
    file: File,
    stamp: Stamp,
    fit: (u32, u32),
    stop: &AtomicBool,
) -> Result<(Tile, Vec<u8>), Refused> {
    let document = Document::open(path, file, stamp, stop)?;
    let page = document.pages.first().ok_or(Refused::Damaged)?;
    let tile = page.fitted(fit);
    let drawn = document.draw(tile, stop)?;
    Ok((tile, drawn.bgra))
}
