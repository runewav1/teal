//! Descendants may keep either end of a terminal open after the child exits.
//! Closing the session's cancellation pipe wakes both workers even then.
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::Arc;

use rustix::event::{PollFd, PollFlags, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};

use crate::io_thread::{IoThread, ResizeSink};

pub(super) fn pipe<T: AsFd>(stream: T) -> io::Result<(T, OwnedFd)> {
    let fd = stream.as_fd().try_clone_to_owned()?;
    Ok((stream, fd))
}

pub(super) fn spawn(
    reader: (impl Read + Send + 'static, impl AsFd + Send + 'static),
    writer: (impl Write + Send + 'static, impl AsFd + Send + 'static),
    resize: impl ResizeSink,
    wake: impl Fn() + Send + 'static,
) -> io::Result<(Box<dyn Read + Send>, IoThread)> {
    let (closed, cancel) = io::pipe()?;
    let closed = Arc::new(closed);
    let reader = Stream::new(reader, closed.clone())?;
    let writer = Stream::new(writer, closed)?;
    let mut io = IoThread::spawn(Box::new(writer), resize, wake)?;
    io.cancel = Some(cancel);
    Ok((Box::new(reader), io))
}

struct Stream<T, F> {
    inner: T,
    fd: F,
    closed: Arc<io::PipeReader>,
}

impl<T, F: AsFd> Stream<T, F> {
    fn new((inner, fd): (T, F), closed: Arc<io::PipeReader>) -> io::Result<Self> {
        // Duplicated descriptors share the same open file description.
        fcntl_setfl(&fd, fcntl_getfl(&fd)? | OFlags::NONBLOCK)?;
        Ok(Self { inner, fd, closed })
    }

    fn transfer(
        &mut self,
        flags: PollFlags,
        mut op: impl FnMut(&mut T) -> io::Result<usize>,
    ) -> io::Result<usize> {
        loop {
            match op(&mut self.inner) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                result => return result,
            }
            let mut fds = [
                PollFd::new(&self.fd, flags),
                PollFd::new(&self.closed, PollFlags::IN),
            ];
            poll(&mut fds, None)?;
            if !fds[1].revents().is_empty() {
                return Ok(0);
            }
        }
    }
}

impl<T: Read, F: AsFd> Read for Stream<T, F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.transfer(PollFlags::IN, |reader| reader.read(buf))
    }
}

impl<T: Write, F: AsFd> Write for Stream<T, F> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.transfer(PollFlags::OUT, |writer| writer.write(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[test]
fn closing_session_interrupts_both_workers_with_inherited_pipes() -> io::Result<()> {
    use std::sync::mpsc;
    use std::time::Duration;
    let (output, inherited_stdout) = io::pipe()?;
    let (inherited_stdin, input) = io::pipe()?;
    let (mut reader, io) = spawn(pipe(output)?, pipe(input)?, super::stdio::NoResize, || {})?;
    let (done, stopped) = mpsc::channel();
    let read_done = done.clone();
    let read = std::thread::spawn(move || {
        let result = reader.read(&mut [0]);
        read_done.send(()).unwrap();
        result
    });
    io.write_owned(vec![1; 4 * 1024 * 1024], false)?;
    // Confirm the writer has started before closing the session.
    let mut ready = [PollFd::new(&inherited_stdin, PollFlags::IN)];
    let timeout = Duration::from_secs(2).try_into().unwrap();
    assert_eq!(poll(&mut ready, Some(&timeout))?, 1);
    let write = std::thread::spawn(move || {
        drop(io);
        done.send(()).unwrap();
    });
    for _ in 0..2 {
        stopped.recv_timeout(Duration::from_secs(2)).unwrap();
    }
    drop((inherited_stdout, inherited_stdin));
    assert_eq!(read.join().unwrap()?, 0);
    write.join().unwrap();
    Ok(())
}
