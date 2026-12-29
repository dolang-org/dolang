//! Opening pipes, and moving bytes through them.

use std::{
    cell::Cell,
    collections::VecDeque,
    future::poll_fn,
    io::{self, IoSlice},
    mem::{self, MaybeUninit},
    os::windows::io::{AsRawHandle as _, RawHandle},
    pin::pin,
    ptr,
    task::{Context, Poll, ready},
    time::Duration,
};

use dolang_winterop::security::{SecDesc, with_security_privilege};
use tokio::{
    io::Interest,
    net::windows::named_pipe::{NamedPipeClient, NamedPipeServer, ServerOptions},
    sync::Mutex,
    task::spawn_blocking,
    time::sleep,
};
use windows_sys::{
    Wdk::Storage::FileSystem::{
        FILE_PIPE_CLOSING_STATE, FILE_PIPE_LOCAL_INFORMATION, FilePipeLocalInformation,
        NtQueryInformationFile,
    },
    Win32::{
        Foundation::{
            ERROR_BROKEN_PIPE, ERROR_PIPE_BUSY, ERROR_PIPE_NOT_CONNECTED, INVALID_HANDLE_VALUE,
        },
        Security::SECURITY_ATTRIBUTES,
        Storage::FileSystem::{
            CreateFileW, FILE_FLAG_OVERLAPPED, FILE_READ_DATA, FILE_WRITE_DATA, OPEN_EXISTING,
            SECURITY_SQOS_PRESENT,
        },
        System::{IO::IO_STATUS_BLOCK, Pipes::DisconnectNamedPipe},
    },
};

use crate::net::{listener::Accept, stream::Transport};

/// Time between attempts to connect to a pipe whose instances are all in use.
const RETRY_INTERVAL: Duration = Duration::from_millis(10);

/// Most bytes one write takes, since the reactor copies them.
const CHUNK: usize = 64 * 1024;

fn is_error(error: &io::Error, code: u32) -> bool {
    error.raw_os_error() == Some(code as i32)
}

/// Either end of a connection.
pub(crate) enum Pipe {
    Client(NamedPipeClient),
    Server(NamedPipeServer),
}

/// Evaluates an expression with either end's pipe.
macro_rules! either {
    ($self:expr, $pipe:ident => $body:expr) => {
        match $self {
            Pipe::Client($pipe) => $body,
            Pipe::Server($pipe) => $body,
        }
    };
}

impl Pipe {
    fn handle(&self) -> RawHandle {
        either!(self, pipe => pipe.as_raw_handle())
    }

    /// Whether the other end closed the connection.
    fn is_closing(&self) -> bool {
        let mut status = IO_STATUS_BLOCK::default();
        let mut info = FILE_PIPE_LOCAL_INFORMATION::default();
        // SAFETY: the handle is open, both outputs are live and of the sizes
        // given, and this query never finishes later.
        let result = unsafe {
            NtQueryInformationFile(
                self.handle(),
                &mut status,
                (&raw mut info).cast(),
                size_of::<FILE_PIPE_LOCAL_INFORMATION>() as u32,
                FilePipeLocalInformation,
            )
        };
        result >= 0 && info.NamedPipeState == FILE_PIPE_CLOSING_STATE
    }
}

impl Transport for Pipe {
    fn poll_read_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        either!(self, pipe => pipe.poll_read_ready(cx))
    }

    fn poll_write_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        either!(self, pipe => pipe.poll_write_ready(cx))
    }

    fn try_recv(&self, mut buf: &mut [MaybeUninit<u8>]) -> io::Result<usize> {
        match either!(self, pipe => pipe.try_read_buf(&mut buf)) {
            // The server disconnected rather than closing its end.
            Err(error) if is_error(&error, ERROR_PIPE_NOT_CONNECTED) => Ok(0),
            res => res,
        }
    }

    fn try_write_vectored(&self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        let mut left = CHUNK;
        let mut chunk = Vec::new();
        for buf in bufs {
            let len = buf.len().min(left);
            chunk.push(IoSlice::new(&buf[..len]));
            left -= len;
            if left == 0 {
                break;
            }
        }
        // The reactor copies the data, starts sending it and reports success.
        // The pipe becomes writable again once that is done, so forget that it
        // was writable: `poll_flush` waits for the next time. An event that
        // comes before `try_io` clears the readiness keeps it set.
        let sent = Cell::new(None);
        let res = either!(self, pipe => pipe.try_io(Interest::WRITABLE, || {
            sent.set(Some(pipe.try_write_vectored(&chunk)?));
            Err::<usize, _>(io::ErrorKind::WouldBlock.into())
        }));
        match (sent.get(), res) {
            (Some(sent), _) => Ok(sent),
            (None, Err(error)) if is_error(&error, ERROR_PIPE_NOT_CONNECTED) => {
                Err(io::ErrorKind::BrokenPipe.into())
            }
            (None, res) => res,
        }
    }

    fn poll_flush(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(self.poll_write_ready(cx))?;
        // The reactor reports a failure to send only from the next write. An
        // empty one is harmless if nothing can read it. It fails with this
        // error only for an earlier write that the other end cut off by
        // closing, and with another if there was none.
        if self.is_closing()
            && let Err(error) = either!(self, pipe => pipe.try_write(&[]))
            && is_error(&error, ERROR_BROKEN_PIPE)
        {
            return Poll::Ready(Err(error));
        }
        Poll::Ready(Ok(()))
    }
}

/// Opens the client end of a pipe.
fn open(name: &str, qos: u32) -> io::Result<NamedPipeClient> {
    let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
    // Tokio's `ClientOptions` asks for `GENERIC_WRITE`. For a pipe that
    // includes the right to create instances, which a server has reason to
    // withhold from its clients.
    // SAFETY: the name is NUL-terminated and outlives the call, and the other
    // pointers may be null.
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            FILE_READ_DATA | FILE_WRITE_DATA,
            0,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | qos,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the handle is of a pipe opened for overlapped I/O, and nothing
    // else owns it.
    unsafe { NamedPipeClient::from_raw_handle(handle) }
}

/// Connects to a pipe by its full name. While all of its instances are in use,
/// this waits.
pub(super) async fn connect(name: String, qos: u32) -> io::Result<Pipe> {
    loop {
        let name = name.clone();
        // Reaching another machine may take a while.
        let opened = spawn_blocking(move || open(&name, qos));
        match opened.await.map_err(io::Error::other)? {
            Ok(pipe) => return Ok(Pipe::Client(pipe)),
            Err(error) if is_error(&error, ERROR_PIPE_BUSY) => sleep(RETRY_INTERVAL).await,
            Err(error) => return Err(error),
        }
    }
}

/// How to create a pipe's instances.
struct Template {
    name: String,
    /// A self-relative security descriptor, aligned as Windows wants it.
    sec_desc: Option<Vec<u32>>,
    has_sacl: bool,
    reject_remote: bool,
}

impl Template {
    fn create(&self, first: bool) -> io::Result<NamedPipeServer> {
        let mut options = ServerOptions::new();
        options
            .first_pipe_instance(first)
            .reject_remote_clients(self.reject_remote);
        let Some(sec_desc) = &self.sec_desc else {
            return options.create(&self.name);
        };
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sec_desc.as_ptr().cast_mut().cast(),
            bInheritHandle: 0,
        };
        let mut create = || {
            // SAFETY: the attributes and the descriptor they point to outlive
            // the call, which doesn't change them.
            unsafe {
                options.create_with_security_attributes_raw(
                    &self.name,
                    ptr::from_mut(&mut attributes).cast(),
                )
            }
        };
        if self.has_sacl {
            with_security_privilege(create)
        } else {
            create()
        }
    }
}

/// A listener's idle instances. A client can connect to one as soon as it
/// exists, so they are the backlog.
pub(crate) struct Instances {
    template: Template,
    /// Held by the accept that waits; others take turns.
    idle: Mutex<VecDeque<NamedPipeServer>>,
}

impl Instances {
    pub(super) fn new(
        name: &str,
        backlog: usize,
        sec_desc: Option<&SecDesc>,
        reject_remote: bool,
    ) -> io::Result<Self> {
        let template = Template {
            name: name.to_owned(),
            sec_desc: sec_desc.map(|sec_desc| {
                let word = |bytes: &[u8]| {
                    let mut word = [0; 4];
                    word[..bytes.len()].copy_from_slice(bytes);
                    u32::from_ne_bytes(word)
                };
                sec_desc.to_bytes().chunks(4).map(word).collect()
            }),
            has_sacl: sec_desc.is_some_and(SecDesc::sacl_present),
            reject_remote,
        };
        let idle = (0..backlog)
            .map(|index| template.create(index == 0))
            .collect::<io::Result<_>>()?;
        Ok(Self {
            template,
            idle: Mutex::new(idle),
        })
    }
}

/// Closes an idle instance and waits until it is gone. Dropping it would leave
/// that to the reactor if it waits for a client or for data, and the name taken
/// until then.
async fn retire(pipe: NamedPipeServer) {
    {
        // Wait for a client, if an accept doesn't already, so that there is
        // something for disconnecting to end.
        let mut connect = pin!(pipe.connect());
        poll_fn(|cx| Poll::Ready(connect.as_mut().poll(cx).is_ready())).await;
    }
    // This ends the wait for a client, or for data from one that connected.
    // Unlike canceling the wait, it makes the reactor report the pipe readable.
    // SAFETY: the pipe is open.
    if unsafe { DisconnectNamedPipe(pipe.as_raw_handle()) } != 0 {
        let _ = pipe.readable().await;
    }
}

impl Accept for Instances {
    type Stream = Pipe;
    type Peer = ();

    async fn accept(&self) -> io::Result<(Pipe, ())> {
        let mut idle = self.idle.lock().await;
        let connected = {
            let mut connects: Vec<_> = idle.iter().map(|pipe| Box::pin(pipe.connect())).collect();
            poll_fn(|cx| {
                for (index, connect) in connects.iter_mut().enumerate() {
                    if let Poll::Ready(res) = connect.as_mut().poll(cx) {
                        return Poll::Ready(res.map(|()| index));
                    }
                }
                Poll::Pending
            })
            .await?
        };
        // Create the replacement first, so the name never disappears. It goes
        // last, so clients that connected to the others go before its own.
        let next = self.template.create(false)?;
        let pipe = idle.remove(connected).expect("the index is of an instance");
        idle.push_back(next);
        Ok((Pipe::Server(pipe), ()))
    }

    async fn stop(&self) {
        let idle = mem::take(&mut *self.idle.lock().await);
        for pipe in idle {
            retire(pipe).await;
        }
    }
}
