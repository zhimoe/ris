//! PTY setup for the existing sandbox launcher, after environment filtering.
use std::{
    fs::File,
    io::{self, Read, Write},
    os::fd::{AsRawFd, FromRawFd},
    sync::Arc,
};
use tokio::{io::unix::AsyncFd, process::Command};

pub(super) type Master = Arc<AsyncFd<File>>;
pub(super) fn attach(cmd: &mut Command) -> io::Result<Master> {
    let (mut master, mut slave) = (-1, -1);
    let mut size = libc::winsize {
        ws_row: 32,
        ws_col: 120,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: openpty initializes both descriptors on success; each is owned once.
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
    for f in [&master, &slave] {
        if unsafe { libc::fcntl(f.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    let fl = unsafe { libc::fcntl(master.as_raw_fd(), libc::F_GETFL) };
    if fl < 0
        || unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, fl | libc::O_NONBLOCK) } < 0
    {
        return Err(io::Error::last_os_error());
    }
    cmd.stdin(slave.try_clone()?)
        .stdout(slave.try_clone()?)
        .stderr(slave);
    // SAFETY: the earlier pre_exec callback calls setsid. fd 0 now refers to
    // the slave. No allocation or locking in the post-fork child.
    unsafe {
        cmd.pre_exec(|| {
            if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    // SAFETY: File owns the descriptor for the entire registration.
    Ok(Arc::new(unsafe { AsyncFd::register(master) }?))
}
pub(super) async fn read(master: &Master, buf: &mut [u8]) -> io::Result<usize> {
    master
        .async_io(tokio::io::Interest::READABLE, |mut f| f.read(buf))
        .await
}
pub(super) async fn write(master: &Master, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        let n = master
            .async_io(tokio::io::Interest::WRITABLE, |mut f| f.write(bytes))
            .await?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        bytes = &bytes[n..];
    }
    Ok(())
}
