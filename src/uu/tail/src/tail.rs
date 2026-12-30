// This file is part of the uutils coreutils package.
//
// For the full copyright and license information, please view the LICENSE
// file that was distributed with this source code.

// spell-checker:ignore (ToDO) seek'd tail'ing ringbuffer ringbuf unwatch
// spell-checker:ignore (ToDO) Uncategorized filehandle Signum memrchr
// spell-checker:ignore (libs) kqueue lseek
// spell-checker:ignore (acronyms)
// spell-checker:ignore (env/flags)
// spell-checker:ignore (jargon) tailable untailable stdlib
// spell-checker:ignore (names)
// spell-checker:ignore (shell/tools)
// spell-checker:ignore (misc)

pub mod args;
pub mod chunks;
mod follow;
mod parse;
mod paths;
mod platform;
mod read;
pub mod text;

pub use args::uu_app;
use args::{FilterMode, Settings, Signum, parse_args};
use chunks::ReverseChunks;
use follow::Observer;
use memchr::{memchr_iter, memrchr_iter};
use paths::{FileExtTail, HeaderPrinter, Input, InputKind, stdout_writer};
use read::ReadAvailable;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, ErrorKind, Read, Seek, SeekFrom, Write, stdin, stdout};
use std::path::{Path, PathBuf};
use uucore::display::Quotable;
use uucore::error::{FromIo, UResult, USimpleError, set_exit_code};
use uucore::fs::FileInformation;
use uucore::{translate, translate_text};

use uucore::{show, show_error};

#[uucore::main]
pub fn uumain(args: impl uucore::Args) -> UResult<()> {
    let settings = parse_args(args)?;

    settings.check_warnings()?;

    match settings.verify() {
        args::VerificationResult::CannotFollowStdinByName => {
            return Err(USimpleError::new(
                1,
                translate!("tail-error-cannot-follow-stdin-by-name", "stdin" => text::DASH.quote()),
            ));
        }
        // Exit early if we do not output anything. Note, that this may break a pipe
        // when tail is on the receiving side.
        args::VerificationResult::NoOutput => return Ok(()),
        args::VerificationResult::Ok => {}
    }

    uu_tail(&settings)
}

fn uu_tail(settings: &Settings) -> UResult<()> {
    let mut printer = HeaderPrinter::new(settings.verbose, true);
    let mut observer = Observer::from(settings);

    observer.start(settings)?;

    // Do an initial tail print of each path's content.
    // Add `path` and `reader` to `files` map if `--follow` is selected.
    for input in &settings.inputs {
        match input.kind() {
            InputKind::Stdin => {
                tail_stdin(settings, &mut printer, input, &mut observer)?;
            }
            InputKind::File(path) if cfg!(unix) && path == &PathBuf::from(text::DEV_STDIN) => {
                tail_stdin(settings, &mut printer, input, &mut observer)?;
            }
            InputKind::File(path) => {
                if let Err(err) = tail_file(settings, &mut printer, input, path, &mut observer, 0) {
                    show!(err);
                }
            }
        }
    }

    if will_follow(settings) {
        follow::follow(observer, settings)?;
    }

    Ok(())
}

// With just stdin and no active --pid, tail ignores -f on a pipe or FIFO.
// Only use the blocking splice loop if no follow loop needs to run.
fn will_follow(settings: &Settings) -> bool {
    settings.follow.is_some()
        && (!settings.has_only_stdin() || settings.pid.is_some_and(|pid| pid != 0))
}

fn tail_file(
    settings: &Settings,
    header_printer: &mut HeaderPrinter,
    input: &Input,
    path: &Path,
    observer: &mut Observer,
    offset: u64,
) -> UResult<()> {
    // some platform has different read error message
    #[cfg(not(unix))]
    if path
        .metadata()
        .is_err_and(|e| e.kind() == ErrorKind::NotFound)
    {
        set_exit_code(1);
        show_error!(
            "{}",
            translate_text!(
                "tail-error-cannot-open-no-such-file",
                "file" => input.display_name,
                "error" => translate!("tail-no-such-file-or-directory")
            )
        );
        observer.add_bad_path(path, input.display_name.as_str(), false)?;
        return Ok(());
    }

    // Stdin is read through a duplicate of fd 0 rather than reopened by
    // path, so the read moves the offset that the caller shares.
    #[cfg(unix)]
    let open_result = if input.is_stdin() {
        use std::os::fd::AsFd;
        stdin().as_fd().try_clone_to_owned().map(File::from)
    } else {
        open_file(path, settings.use_nonblocking())
    };
    #[cfg(not(unix))]
    let open_result = open_file(path, settings.use_nonblocking());

    let mut file = match open_result {
        Ok(file) => file,
        // Windows normally denies opening a directory as a file.
        #[cfg(windows)]
        Err(e) if e.kind() == ErrorKind::PermissionDenied && path.is_dir() => {
            header_printer.print_input(input)?;
            return report_directory(
                settings,
                input,
                path,
                observer,
                translate!("tail-is-a-directory"),
            );
        }
        Err(e) if e.kind() == ErrorKind::PermissionDenied => {
            observer.add_bad_path(path, input.display_name.as_str(), false)?;
            show!(e.map_err_context(|| {
                translate_text!("tail-error-cannot-open-for-reading", "file" => input.display_name)
            }));
            return Ok(());
        }
        Err(e) => {
            observer.add_bad_path(path, input.display_name.as_str(), false)?;
            return Err(e.map_err_context(|| {
                translate_text!("tail-error-cannot-open-for-reading", "file" => input.display_name)
            }));
        }
    };
    let st = file.metadata()?;
    // When our output goes to this very file (`tail f >> f`), it
    // ends where it ended when we opened it. Reading on to the
    // moving end of file would copy our own output back, forever.
    let end = (st.is_file() && is_stdout(&file)).then_some(st.len());
    header_printer.print_input(input)?;
    if st.is_dir() {
        // Preserve the read error. Some filesystems can return raw
        // directory entries, which should never be copied to stdout.
        let error = match file.read(&mut [0]) {
            // WASI Preview 1 can return EBADF when reading a directory.
            #[cfg(all(target_os = "wasi", target_env = "p1"))]
            Err(e) if e.raw_os_error() == Some(libc::EBADF) => translate!("tail-is-a-directory"),
            Err(e) if e.kind() != ErrorKind::IsADirectory => uucore::error::strip_errno(&e),
            _ => translate!("tail-is-a-directory"),
        };
        return report_directory(settings, input, path, observer, error);
    }
    let blksize_limit = uucore::fs::sane_blksize::sane_blksize_from_metadata(&st);
    if !settings.presume_input_pipe
        && file.is_seekable(if input.is_stdin() { offset } else { 0 })
        && (!st.is_file() || st.len() > blksize_limit)
    {
        bounded_tail(&mut file, settings, end)?;
    } else {
        let remaining = match end {
            Some(end) => end.saturating_sub(file.stream_position()?),
            None => u64::MAX,
        };
        unbounded_tail(&file, remaining, settings)?;
    }
    let reader = BufReader::new(file);
    if input.is_tailable() {
        observer.add_path(
            path,
            input.display_name.as_str(),
            Some(Box::new(reader)),
            true,
        )?;
    } else {
        observer.add_bad_path(path, input.display_name.as_str(), false)?;
    }

    Ok(())
}

fn report_directory(
    settings: &Settings,
    input: &Input,
    path: &Path,
    observer: &mut Observer,
    error: String,
) -> UResult<()> {
    set_exit_code(1);
    show_error!(
        "{}",
        translate_text!("tail-error-reading-file", "file" => input.display_name, "error" => error)
    );
    if settings.follow.is_some() {
        let msg = if settings.retry {
            ""
        } else {
            &translate!("tail-giving-up-on-this-name")
        };
        show_error!(
            "{}",
            translate_text!("tail-error-cannot-follow-file-type", "file" => input.display_name, "msg" => msg)
        );
    }
    if observer.follow_name_retry() {
        observer.add_bad_path(path, input.display_name.as_str(), false)?;
    }
    Ok(())
}

/// Keep opens and reads nonblocking with --pid so the follow loop can check
/// whether the monitored process is still alive, even while a writer is idle.
#[cfg(unix)]
fn open_file(path: &Path, nonblocking: bool) -> io::Result<File> {
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;

    OpenOptions::new()
        .read(true)
        .custom_flags(if nonblocking { libc::O_NONBLOCK } else { 0 })
        .open(path)
}

#[cfg(not(unix))]
fn open_file(path: &Path, _nonblocking: bool) -> io::Result<File> {
    File::open(path)
}

/// Whether `file` is the file that standard output writes to.
fn is_stdout<
    #[cfg(not(windows))] F: std::os::fd::AsFd,
    #[cfg(windows)] F: std::os::windows::io::AsRawHandle,
>(
    file: &F,
) -> bool {
    matches!(
        (FileInformation::from_file(file), FileInformation::from_file(&stdout())),
        (Ok(input), Ok(output)) if input == output
    )
}

/// How much of standard input to read: all of it, unless it is the regular
/// file that standard output writes to (`tail < f >> f`), which ends where
/// it ended when we started. On macOS and Windows, such a file is not resolved
/// to a path, so it is read here rather than by `tail_file`.
fn stdin_limit() -> u64 {
    #[cfg(windows)]
    use std::os::windows::io::AsHandle;

    #[cfg(unix)]
    if let Ok(st) = rustix::fs::fstat(stdin())
        && rustix::fs::FileType::from_raw_mode(st.st_mode).is_file()
        && is_stdout(&stdin())
        && let Ok(pos) = rustix::fs::tell(stdin())
    {
        return u64::try_from(st.st_size).unwrap_or(0).saturating_sub(pos);
    }
    // A duplicate of the handle shares its file position, and closing it
    // leaves standard input open.
    #[cfg(windows)]
    if let Ok(file) = stdin().as_handle().try_clone_to_owned().map(File::from)
        && let Ok(st) = file.metadata()
        && st.is_file()
        && is_stdout(&file)
        && let Ok(pos) = (&file).stream_position()
    {
        return st.len().saturating_sub(pos);
    }
    u64::MAX
}

fn tail_stdin(
    settings: &Settings,
    header_printer: &mut HeaderPrinter,
    input: &Input,
    observer: &mut Observer,
) -> UResult<()> {
    // on macOS, resolve() will always return None for stdin,
    // we need to detect if stdin is a directory ourselves.
    // fstat-ing certain descriptors under /dev/fd fails with
    // bad file descriptor or might not catch directory cases
    // e.g. see the differences between running ls -l /dev/stdin /dev/fd/0
    // on macOS and Linux.
    #[cfg(target_vendor = "apple")]
    if uucore::fs::is_stdin_directory(&stdin()) {
        set_exit_code(1);
        show_error!(
            "{}",
            translate_text!("tail-error-cannot-open-no-such-file", "file" => input.display_name, "error" => translate!("tail-no-such-file-or-directory"))
        );
        return Ok(());
    }

    // Check if stdin was closed before Rust reopened it as /dev/null
    if paths::stdin_is_bad_fd() {
        set_exit_code(1);
        show_error!(
            "{}",
            translate!("tail-error-cannot-fstat", "file" => translate!("tail-stdin-header").quote(), "error" => translate!("tail-bad-fd"))
        );
        show_error!("{}", translate!("tail-no-files-remaining"));
        return Ok(());
    }

    if let Some(path) = input.resolve() {
        #[cfg(not(unix))]
        let stdin_offset = 0;
        // Save the current seek position/offset of a stdin redirected file.
        // This is needed to pass "gnu/tests/tail-2/start-middle.sh"
        #[cfg(unix)]
        let stdin_offset = rustix::fs::tell(stdin()).unwrap_or(0); // fifo
        tail_file(
            settings,
            header_printer,
            input,
            &path,
            observer,
            stdin_offset,
        )?;
    } else {
        // pipe
        // Taken before the header, which may be appended to standard input.
        let limit = stdin_limit();
        header_printer.print_input(input)?;
        if paths::stdin_is_bad_fd() {
            set_exit_code(1);
            show_error!(
                "{}",
                translate!("tail-error-cannot-fstat", "file" => translate!("tail-stdin-header"), "error" => translate!("tail-bad-fd"))
            );
            if settings.follow.is_some() {
                show_error!(
                    "{}",
                    translate!("tail-error-reading-file", "file" => translate!("tail-stdin-header"), "error" => translate!("tail-bad-fd"))
                );
            }
        } else {
            unbounded_tail(stdin().lock(), limit, settings)?;
        }
    }

    Ok(())
}

/// Find the end of the requested line, or subtract a whole block's
/// delimiters from the number left to skip.
fn skip_lines(buf: &[u8], delimiter: u8, remaining: &mut u64) -> Option<usize> {
    if *remaining == 1 {
        return memchr::memchr(delimiter, buf).map(|pos| pos + 1);
    }
    // Count whole chunks, then visit individual delimiters only in the
    // chunk containing the requested line.
    for (i, chunk) in buf.chunks(chunks::BUFFER_SIZE).enumerate() {
        let count = memchr_iter(delimiter, chunk).count() as u64;
        if count >= *remaining {
            return memchr_iter(delimiter, chunk)
                .nth(*remaining as usize - 1)
                .map(|pos| i * chunks::BUFFER_SIZE + pos + 1);
        }
        *remaining -= count;
    }
    None
}

/// Find the index after the given number of instances of a given byte.
///
/// This function reads through a given reader until `num_delimiters`
/// instances of `delimiter` have been seen, returning the index of
/// the byte immediately following that delimiter. If there are fewer
/// than `num_delimiters` instances of `delimiter`, this returns the
/// total number of bytes read from the `reader` until EOF.
///
/// # Errors
///
/// This function returns an error if there is an error during reading
/// from `reader`.
///
/// # Examples
///
/// Basic usage:
///
/// ```rust,ignore
/// use std::io::Cursor;
///
/// let mut reader = Cursor::new("a\nb\nc\nd\ne\n");
/// let i = forwards_thru_file(&mut reader, 2, b'\n').unwrap();
/// assert_eq!(i, 4);
/// ```
///
/// If `num_delimiters` is zero, then this function always returns
/// zero:
///
/// ```rust,ignore
/// use std::io::Cursor;
///
/// let mut reader = Cursor::new("a\n");
/// let i = forwards_thru_file(&mut reader, 0, b'\n').unwrap();
/// assert_eq!(i, 0);
/// ```
///
/// If there are fewer than `num_delimiters` instances of `delimiter`
/// in the reader, then this function returns the total number of
/// bytes read:
///
/// ```rust,ignore
/// use std::io::Cursor;
///
/// let mut reader = Cursor::new("a\n");
/// let i = forwards_thru_file(&mut reader, 2, b'\n').unwrap();
/// assert_eq!(i, 2);
/// ```
fn forwards_thru_file(
    reader: &mut impl Read,
    num_delimiters: u64,
    delimiter: u8,
) -> io::Result<usize> {
    // If num_delimiters == 0, always return 0.
    if num_delimiters == 0 {
        return Ok(0);
    }
    let mut buf = [0; 32 * 1024];
    let mut total = 0;
    let mut remaining = num_delimiters;
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return Ok(total),
            Ok(n) => {
                if let Some(offset) = skip_lines(&buf[..n], delimiter, &mut remaining) {
                    return Ok(total + offset);
                }
                total += n;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => (),
            Err(e) => return Err(e),
        }
    }
}

/// Iterate over bytes in the file, in reverse, until we find the
/// `num_delimiters` instance of `delimiter`, starting from `end`. The `file` is
/// left seek'd to the position just after that delimiter.
fn backwards_thru_file(
    file: &mut File,
    num_delimiters: u64,
    delimiter: u8,
    end: SeekFrom,
) -> io::Result<()> {
    if num_delimiters == 0 {
        file.seek(end)?;
        return Ok(());
    }
    // This variable counts the number of delimiters found in the file
    // so far (reading from the end of the file toward the beginning).
    let mut counter = 0;
    let mut first_slice = true;
    for slice in ReverseChunks::new(file, end)? {
        // Iterate over each byte in the slice in reverse order.
        let mut iter = memrchr_iter(delimiter, &slice);

        // Ignore a trailing newline in the last block, if there is one.
        if first_slice {
            if slice.last().is_some_and(|&c| c == delimiter) {
                iter.next();
            }
            first_slice = false;
        }

        // For each byte, increment the count of the number of
        // delimiters found. If we have found more than the specified
        // number of delimiters, terminate the search and seek to the
        // appropriate location in the file.
        for i in iter {
            counter += 1;
            if counter >= num_delimiters {
                // We should never over-count - assert that.
                assert_eq!(counter, num_delimiters);
                // After each iteration of the outer loop, the
                // cursor in the file is at the *beginning* of the
                // block, so seeking forward by `i + 1` bytes puts
                // us right after the found delimiter.
                file.seek(SeekFrom::Current((i + 1) as i64))?;
                return Ok(());
            }
        }
    }
    Ok(())
}

/// When tail'ing a file, we do not need to read the whole file from start to
/// finish just to find the last n lines or bytes. Instead, we can seek to the
/// end of the file, and then read the file "backwards" in blocks of size
/// `BLOCK_SIZE` until we find the location of the first line/byte. This ends up
/// being a nice performance win for very large files.
///
/// If `end` is given, nothing at or beyond that offset is printed.
fn bounded_tail(file: &mut File, settings: &Settings, end: Option<u64>) -> UResult<()> {
    debug_assert!(!settings.presume_input_pipe);
    let start = file.stream_position()?;
    let mut limit = None;
    // Counting from the end starts at `end`: our own output, such as the
    // header, may already have been appended beyond it.
    let eof = end.map_or(SeekFrom::End(0), SeekFrom::Start);

    // Find the position in the file to start printing from.
    match &settings.mode {
        FilterMode::Lines(Signum::Negative(count), delimiter) => {
            backwards_thru_file(file, *count, *delimiter, eof)?;
        }
        FilterMode::Lines(Signum::Positive(count), delimiter) if count > &1 => {
            let i = forwards_thru_file(file, *count - 1, *delimiter)?;
            file.seek(SeekFrom::Start(start + i as u64))?;
        }
        FilterMode::Lines(Signum::MinusZero, _) | FilterMode::Bytes(Signum::MinusZero) => {
            file.seek(eof)?;
        }
        FilterMode::Bytes(Signum::Negative(count)) => {
            // Never include bytes preceding the current input position.
            let end = file.seek(eof)?;
            file.seek(SeekFrom::Start(end.saturating_sub(*count).max(start)))?;
            limit = Some(*count);
        }
        FilterMode::Bytes(Signum::Positive(count)) if count > &1 => {
            // GNU `tail` seems to index bytes and lines starting at 1, not
            // at 0. It seems to treat `+0` and `+1` as the same thing.
            // A start offset past the largest seekable position makes the
            // underlying `lseek` fail with `EINVAL`; treat that like a start
            // beyond the end of the file and produce no output.
            file.seek(SeekFrom::Start(start.saturating_add(*count - 1)))
                .or_else(|_| file.seek(SeekFrom::End(0)))?;
        }
        _ => {}
    }

    if let Some(end) = end {
        let remaining = end.saturating_sub(file.stream_position()?);
        limit = Some(limit.map_or(remaining, |limit| limit.min(remaining)));
    }

    print_target_section(file, limit)?;
    Ok(())
}

fn unbounded_tail<
    #[cfg(any(target_os = "linux", target_os = "android"))] R: Read + rustix::fd::AsFd,
    #[cfg(not(any(target_os = "linux", target_os = "android")))] R: Read,
>(
    input: R,
    limit: u64,
    settings: &Settings,
) -> UResult<()> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let mut input_size = if will_follow(settings) {
        None
    } else {
        pipe_size(&input).unwrap_or(None)
    };

    let capacity = chunks::BLOCK_SIZE as usize;
    // A short read buffer can discard part of a packet if a pipe
    // switches from byte to packet mode. Allow a full pipe per read.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let capacity = if input_size.is_some() {
        uucore::pipes::MAX_ROOTLESS_PIPE_SIZE
    } else {
        capacity
    };

    let (mut skip, delimiter) = match settings.mode {
        FilterMode::Lines(Signum::PlusZero, _) | FilterMode::Bytes(Signum::PlusZero) => (0, None),
        FilterMode::Lines(Signum::Positive(n), sep) => (n - 1, Some(sep)),
        FilterMode::Bytes(Signum::Positive(n)) => (n - 1, None),
        _ => {
            #[cfg(any(target_os = "linux", target_os = "android"))]
            if let Some(size) = input_size {
                grow_pipe(&input, size);
            }
            return tail_from_end(input.take(limit), settings, capacity);
        }
    };

    let mut input = input.take(limit);
    let mut writer = stdout_writer();
    writer.flush()?;
    // Start with a normal read even for +1. A full block drains any
    // read-ahead in stdin's smaller buffer before we use its descriptor.
    let mut buf = vec![0; capacity];
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let mut pipe = input_size.is_some();
    loop {
        let n = match ReadAvailable::new(&mut input).read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        // Grow only after the first read. Otherwise a fast producer can fill
        // the larger pipe before we get a chance to switch to splice.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if let Some(size) = input_size.take() {
            grow_pipe(input.get_ref(), size);
        }
        let start = if skip == 0 {
            0
        } else if let Some(sep) = delimiter {
            let Some(offset) = skip_lines(&buf[..n], sep, &mut skip) else {
                continue;
            };
            skip = 0;
            offset
        } else {
            let bytes = skip.min(n as u64);
            skip -= bytes;
            bytes as usize
        };
        if start == n {
            // Do not probe stdout until we know there is something to write.
            #[cfg(any(target_os = "linux", target_os = "android"))]
            if pipe && skip != 0 {
                // Only a byte offset can remain here. Both results report
                // how much was discarded, even on partial failure.
                skip -= uucore::pipes::discard_n_bytes(input.get_ref(), skip)
                    .unwrap_or_else(|done| done);
                pipe = skip == 0;
            }
            continue;
        }

        #[cfg(any(target_os = "linux", target_os = "android"))]
        let pipe_out = if std::mem::take(&mut pipe)
            && let Ok(size) = pipe_size(&writer)
        {
            if let Some(size) = size {
                grow_pipe(&writer, size);
            }
            Some(size.is_some())
        } else {
            None
        };

        // Emit the suffix before the next blocking read or a direct transfer.
        #[cfg(unix)]
        uucore::io::RawWriter(&writer).write_all(&buf[start..n])?;
        #[cfg(not(unix))]
        {
            writer.write_all(&buf[start..n])?;
            writer.flush()?;
        }

        #[cfg(any(target_os = "linux", target_os = "android"))]
        if let Some(pipe_out) = pipe_out {
            // A splice loop may keep running indefinitely.
            drop(buf);
            if splice_remaining(input.get_ref(), &writer, pipe_out)? {
                return Ok(());
            }
            buf = vec![0; capacity];
        }
    }
}

/// A failed probe must not route a pipe through the direct file path.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn pipe_size(fd: &impl rustix::fd::AsFd) -> io::Result<Option<usize>> {
    if let Ok(size) = rustix::pipe::fcntl_getpipe_size(fd) {
        return Ok(Some(size));
    }
    // A sandbox may block the size query. Still allow splice without resizing.
    let st = rustix::fs::fstat(fd)?;
    Ok(rustix::fs::FileType::from_raw_mode(st.st_mode)
        .is_fifo()
        .then_some(uucore::pipes::MAX_ROOTLESS_PIPE_SIZE))
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn grow_pipe(fd: &impl rustix::fd::AsFd, size: usize) {
    use rustix::pipe::fcntl_setpipe_size;
    use uucore::pipes::MAX_ROOTLESS_PIPE_SIZE;

    // A lower pipe-max-size can still allow a larger pipe. Linux
    // rounds capacities up to powers of two.
    let mut target = MAX_ROOTLESS_PIPE_SIZE;
    while target > size && fcntl_setpipe_size(fd, target) == Err(rustix::io::Errno::PERM) {
        target /= 2;
    }
}

/// Return false to continue with read/write at the current pipe position.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn splice_remaining(
    input: &impl rustix::fd::AsFd,
    output: &impl rustix::fd::AsFd,
    pipe_out: bool,
) -> io::Result<bool> {
    use rustix::fd::AsFd as _;
    use rustix::io::{Errno, retry_on_intr};
    use uucore::pipes::{MAX_ROOTLESS_PIPE_SIZE, splice};

    // An unsupported transfer can occur after earlier blocks succeeded.
    fn transfer(
        src: &impl rustix::fd::AsFd,
        dst: &impl rustix::fd::AsFd,
        len: usize,
    ) -> io::Result<Option<usize>> {
        match retry_on_intr(|| splice(src, dst, len)) {
            Ok(n) => Ok(Some(n)),
            Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP | Errno::PERM | Errno::AGAIN) => {
                Ok(None)
            }
            Err(err) => Err(err.into()),
        }
    }

    // A pipe-to-pipe splice can propagate packet boundaries, causing short
    // downstream reads to discard data. Use a stream socket as a broker.
    // This also avoids SIGPIPE when the reader closes just before EOF.
    let broker = if pipe_out {
        // Packet-mode output needs normal writes to create packets.
        if rustix::fs::fcntl_getfl(output)
            .map_or(true, |flags| flags.contains(rustix::fs::OFlags::DIRECT))
        {
            return Ok(false);
        }
        let Ok(pair) = std::os::unix::net::UnixStream::pair() else {
            return Ok(false);
        };
        // Don't block waiting for ourselves to drain the socket.
        if pair.1.set_nonblocking(true).is_err() {
            return Ok(false);
        }
        // Linux doubles SO_SNDBUF. Aim for one full transfer.
        let _ =
            rustix::net::sockopt::set_socket_send_buffer_size(&pair.1, MAX_ROOTLESS_PIPE_SIZE / 2);
        Some(pair)
    } else {
        None
    };
    let dest = broker
        .as_ref()
        .map_or_else(|| output.as_fd(), |(_, w)| w.as_fd());
    while let Some(mut pending) = transfer(input, &dest, MAX_ROOTLESS_PIPE_SIZE)? {
        if pending == 0 {
            return Ok(true);
        }
        let Some((reader, _)) = &broker else { continue };
        while pending > 0 {
            let Some(n @ 1..) = transfer(reader, output, pending)? else {
                // The input has advanced past these bytes. Drain just the
                // unwritten part before resuming reads from the original pipe.
                io::copy(
                    &mut reader.take(pending as u64),
                    &mut uucore::io::RawWriter(output),
                )?;
                return Ok(false);
            };
            pending -= n;
        }
    }
    Ok(false)
}

fn tail_from_end(input: impl Read, settings: &Settings, capacity: usize) -> UResult<()> {
    let mut reader = ReadAvailable::new(BufReader::with_capacity(capacity, input));
    let mut writer = BufWriter::new(stdout_writer());
    match settings.mode {
        FilterMode::Lines(Signum::Negative(count), sep) => {
            let mut chunks = chunks::LinesChunkBuffer::new(sep, count);
            chunks.fill(&mut reader)?;
            chunks.write(&mut writer)?;
        }
        FilterMode::Bytes(Signum::Negative(count)) => {
            let mut chunks = chunks::BytesChunkBuffer::new(count);
            chunks.fill(&mut reader)?;
            chunks.write(&mut writer)?;
        }
        FilterMode::Lines(Signum::MinusZero, sep) => {
            let mut chunks = chunks::LinesChunkBuffer::new(sep, 0);
            chunks.fill(&mut reader)?;
            chunks.write(&mut writer)?;
        }
        _ => {}
    }
    writer.flush()?;
    Ok(())
}

// Print the target section of the file
// use zero-copy on Linux
fn print_target_section<
    #[cfg(any(target_os = "linux", target_os = "android"))] R: Read + rustix::fd::AsFd,
    #[cfg(not(any(target_os = "linux", target_os = "android")))] R: Read,
>(
    file: &mut R,
    limit: Option<u64>,
) -> UResult<()> {
    let mut stdout = stdout_writer();
    if let Some(limit) = limit {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        uucore::pipes::send_n_bytes(file, &mut stdout, limit)?;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            let mut reader = file.take(limit);
            io::copy(&mut reader, &mut stdout)?;
        }
    } else {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if uucore::pipes::splice_unbounded_auto::<true>(file, &mut stdout)
            .map_err(io::Error::from)?
            .is_err()
        {
            io::copy(file, &mut stdout)?;
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        io::copy(file, &mut stdout)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {

    use crate::forwards_thru_file;
    use std::io::Cursor;

    #[test]
    fn test_forwards_thru_file_zero() {
        let mut reader = Cursor::new("a\n");
        let i = forwards_thru_file(&mut reader, 0, b'\n').unwrap();
        assert_eq!(i, 0);
    }

    #[test]
    fn test_forwards_thru_file_basic() {
        //                   01 23 45 67 89
        let mut reader = Cursor::new("a\nb\nc\nd\ne\n");
        let i = forwards_thru_file(&mut reader, 2, b'\n').unwrap();
        assert_eq!(i, 4);
    }

    #[test]
    fn test_forwards_thru_file_across_blocks() {
        let mut data = vec![b'\0'; 64 * 1024];
        data.extend_from_slice(b"one\0two\0three");
        let mut reader = Cursor::new(data);
        let i = forwards_thru_file(&mut reader, 64 * 1024 + 2, b'\0').unwrap();
        assert_eq!(i, 64 * 1024 + 8);
    }

    #[test]
    fn test_forwards_thru_file_past_end() {
        let mut reader = Cursor::new("x\n");
        let i = forwards_thru_file(&mut reader, 2, b'\n').unwrap();
        assert_eq!(i, 2);
    }
}
