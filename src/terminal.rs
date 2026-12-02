use crate::error::Error;
use crate::event::Listener;
use rio_vt::ansi::CursorShape;
use rio_vt::crosswords::Crosswords;
use rio_vt::crosswords::CrosswordsSize;
use rio_vt::event::sync::FairMutex;
use rio_vt::event::{Msg, WindowId, WindowSize};
use rio_vt::performer::Machine;
use std::sync::Arc;

fn size(cols: usize, rows: usize, cell_w: usize, cell_h: usize) -> CrosswordsSize {
    CrosswordsSize::new_with_dimensions(cols, rows, 0, 0, cell_w as u32, cell_h as u32)
}

pub(crate) struct PtyHandle {
    pub(crate) channel: rio_vt::corcovado::channel::Sender<Msg>,
    pub(crate) _thread: std::thread::JoinHandle<(
        Machine<rio_vt::teletypewriter::Pty, Listener>,
        rio_vt::performer::State,
    )>,
}

pub(crate) struct Tab {
    pub(crate) id: usize,
    pub(crate) title: String,
    pub(crate) terminal: Arc<FairMutex<Crosswords<Listener>>>,
    pub(crate) pty: PtyHandle,
    /// PTY master fd and shell pid, for the foreground process's directory.
    foreground: Option<(i32, u32)>,
}

#[cfg(not(windows))]
fn foreground_identity(pty: &rio_vt::teletypewriter::Pty) -> Option<(i32, u32)> {
    Some((***pty, *pty.child.pid as u32))
}

#[cfg(windows)]
fn foreground_identity(_: &rio_vt::teletypewriter::Pty) -> Option<(i32, u32)> {
    None
}

/// Columns and rows accepted by the PTY winsize and by `rio-vt`.
///
/// Zero columns reach an unsafe row initializer that only `debug_assert`s
/// `columns >= 1`. Values above `u16::MAX` truncate when stored in a winsize.
pub(crate) fn checked_grid(cols: usize, rows: usize) -> Result<(u16, u16), Error> {
    match (u16::try_from(cols), u16::try_from(rows)) {
        (Ok(cols), Ok(rows)) if cols >= 1 && rows >= 1 => Ok((cols, rows)),
        _ => Err(Error::GridSize { cols, rows }),
    }
}

/// Pixel extent of `cells` cells. Saturates at `u16::MAX` because winsize
/// stores pixels in a `u16` and the value is advisory.
fn winsize_px(cells: u16, cell_px: usize) -> u16 {
    usize::from(cells)
        .checked_mul(cell_px)
        .and_then(|px| u16::try_from(px).ok())
        .unwrap_or(u16::MAX)
}

/// Pixel extent that has to fit in a window size (`u32`).
pub(crate) fn cells_to_px(
    cells: usize,
    cell_px: usize,
    cols: usize,
    rows: usize,
) -> Result<u32, Error> {
    cells
        .checked_mul(cell_px)
        .and_then(|px| u32::try_from(px).ok())
        .ok_or(Error::GridSize { cols, rows })
}

/// Terminal identity advertised to applications in the PTY.
///
/// `xterm-256color` is present on essentially every Unix system and matches
/// the colours, mouse protocols and bracketed paste uterm implements. The
/// login-shell path on macOS otherwise sets `TERM=rio`, whose terminfo is not
/// installed here; the explicit `-- command` path sets no TERM at all.
fn child_env() -> Vec<(String, String)> {
    vec![
        ("TERM".to_owned(), "xterm-256color".to_owned()),
        ("COLORTERM".to_owned(), "truecolor".to_owned()),
    ]
}

impl Tab {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        id: usize,
        cols: usize,
        rows: usize,
        cell_w: usize,
        cell_h: usize,
        listener: Listener,
        command: &[String],
        cwd: Option<&str>,
    ) -> Result<Self, Error> {
        let (cols_u16, rows_u16) = checked_grid(cols, rows)?;
        let cols = usize::from(cols_u16);
        let rows = usize::from(rows_u16);
        let terminal = Arc::new(FairMutex::new(Crosswords::new(
            size(cols, rows, cell_w, cell_h),
            CursorShape::Block,
            listener.clone(),
            WindowId::from(0),
            id,
            10_000,
        )));
        let cwd = cwd.map(str::to_owned).or_else(|| {
            std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
        });
        let (program, args) = match command.split_first() {
            Some((program, args)) => (Some(program.as_str()), args.to_vec()),
            None => (None, Vec::new()),
        };
        let pty = rio_vt::teletypewriter::create_pty_with_spawn(
            program,
            args,
            &cwd,
            Some(child_env()),
            cols_u16,
            rows_u16,
            winsize_px(cols_u16, cell_w),
            winsize_px(rows_u16, cell_h),
        )?;
        let foreground = foreground_identity(&pty);
        let machine = Machine::new(terminal.clone(), pty, listener, WindowId::from(0), id)
            .map_err(Error::Machine)?;
        let channel = machine.channel();
        let thread = machine.spawn();
        Ok(Tab {
            id,
            title: "shell".to_string(),
            terminal,
            pty: PtyHandle {
                channel,
                _thread: thread,
            },
            foreground,
        })
    }

    /// The shell's directory: OSC 7 when reported (already host-checked by
    /// rio-vt), otherwise the OS's view of the foreground process.
    pub(crate) fn cwd(&self) -> Option<String> {
        let reported = {
            let term = self.terminal.lock();
            term.current_directory.clone()
        };
        if let Some(dir) = reported {
            return Some(dir.to_string_lossy().into_owned());
        }
        #[cfg(not(windows))]
        if let Some((fd, pid)) = self.foreground {
            return rio_vt::teletypewriter::foreground_process_path(fd, pid)
                .ok()
                .map(|path| path.to_string_lossy().into_owned());
        }
        None
    }

    pub(crate) fn resize(
        &self,
        cols: usize,
        rows: usize,
        cell_w: usize,
        cell_h: usize,
    ) -> Result<(), Error> {
        let (cols_u16, rows_u16) = checked_grid(cols, rows)?;
        {
            let mut term = self.terminal.lock();
            term.resize(size(
                usize::from(cols_u16),
                usize::from(rows_u16),
                cell_w,
                cell_h,
            ));
        }
        let _ = self.pty.channel.send(Msg::Resize(WindowSize {
            rows: rows_u16,
            cols: cols_u16,
            width: winsize_px(cols_u16, cell_w),
            height: winsize_px(rows_u16, cell_h),
        }));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewport_pinning_and_return_to_bottom() {
        use rio_vt::ansi::CursorShape;
        use rio_vt::crosswords::Crosswords;
        use rio_vt::event::{VoidListener, WindowId};

        let mut term = Crosswords::new(
            size(80, 50, 10, 20),
            CursorShape::Block,
            VoidListener,
            WindowId::from(0),
            0,
            10_000,
        );
        for step in 0..60 {
            if step > 0 {
                term.scroll_up_relative(rio_vt::crosswords::pos::Line(0), 1);
            }
            term.write_at_cursor('x');
        }
        assert_eq!(term.display_offset(), 0);
        term.resize(size(80, 24, 10, 20));
        assert_eq!(term.display_offset(), 0, "resize pins the view");
        for _ in 60..70 {
            term.scroll_up_relative(rio_vt::crosswords::pos::Line(0), 1);
            term.write_at_cursor('x');
        }
        assert_eq!(term.display_offset(), 0, "new output leaves the bottom");

        // rio-vt pins a scrolled-up viewport while output arrives; returning
        // to the bottom is an explicit action.
        term.scroll_display(rio_vt::crosswords::grid::Scroll::Delta(20));
        for _ in 70..80 {
            term.scroll_up_relative(rio_vt::crosswords::pos::Line(0), 1);
            term.write_at_cursor('x');
        }
        assert!(term.display_offset() > 0, "a scrolled view stays pinned");
        term.scroll_display(rio_vt::crosswords::grid::Scroll::Bottom);
        assert_eq!(
            term.display_offset(),
            0,
            "returning to the bottom follows output"
        );
    }

    #[test]
    fn child_gets_a_usable_term() {
        let env = child_env();
        assert!(env
            .iter()
            .any(|(key, value)| key == "TERM" && !value.is_empty()));
    }
}
