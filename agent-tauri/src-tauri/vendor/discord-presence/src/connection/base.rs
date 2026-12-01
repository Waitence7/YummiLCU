use std::{
    io::{Read, Write},
    marker::Sized,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

use num_traits::FromPrimitive;
use serde_json::json;

use crate::{
    connection::location::SocketId,
    error::{DiscordError, Result},
    models::message::{Message, OpCode, MAX_RPC_FRAME_SIZE, MAX_RPC_MESSAGE_SIZE},
};

/// Wait for a non-blocking connection until it's complete.
fn try_until_done<T, F>(mut operation: F) -> Result<T>
where
    F: FnMut() -> Result<T>,
{
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if Instant::now() >= deadline {
            return Err(DiscordError::IoError(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "Discord IPC handshake timed out",
            )));
        }
        match operation() {
            Ok(v) => return Ok(v),
            Err(why) if !why.io_would_block() => return Err(why),
            _ => {}
        }

        thread::sleep(Duration::from_micros(500));
    }
}

pub trait Connection: Sized {
    type Socket: Write + Read;

    /// Time for socket read/write operations
    /// 1 second higher than Discord's rate limit timeout of 15 seconds
    #[cfg(unix)]
    const READ_WRITE_TIMEOUT: Duration = Duration::from_secs(16);

    /// The internally stored socket connection.
    fn socket(&mut self) -> &mut Self::Socket;

    /// The base path were the socket is located.
    fn ipc_path() -> PathBuf;

    /// Establish a new connection to the server, without specifying a location.
    fn connect() -> Result<Self> {
        Self::connect_with_id(SocketId::blank())
    }

    fn connect_with_id(id: SocketId) -> Result<Self>;

    /// The full socket path.
    fn socket_path(id: SocketId) -> PathBuf {
        let ipc_root = Self::ipc_path();

        id.resolve_path(&ipc_root)
            .unwrap_or_else(|| ipc_root.join(format!("discord-ipc-{}", id.get_number())))
    }

    /// Perform a handshake on this socket connection.
    /// Will block until complete.
    fn handshake(&mut self, client_id: u64) -> Result<Message> {
        let hs = json![{
            "client_id": client_id.to_string(),
            "v": 1,
            "nonce": crate::nonce()
        }];

        let msg = Message::new(OpCode::Handshake, hs)?;

        try_until_done(|| self.send(&msg))?;

        let msg = try_until_done(|| self.recv())?;

        Ok(msg)
    }

    /// Send a message to the server.
    fn send(&mut self, message: &Message) -> Result<()> {
        match message.encode() {
            Err(why) => error!("{why:?}"),
            Ok(bytes) => {
                assert!(bytes.len() <= MAX_RPC_FRAME_SIZE);
                self.socket().write_all(&bytes)?;
            }
        }

        trace!("-> {message:?}");
        Ok(())
    }

    /// Receive one complete IPC frame. Named pipes and sockets may deliver
    /// a header or payload in fragments. Do not discard a partial frame.
    fn recv(&mut self) -> Result<Message> {
        let mut header = [0_u8; 8];
        let first = self.try_read(&mut header)?;
        if first == 0 {
            return Err(DiscordError::ConnectionClosed);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        self.finish_read(&mut header[first..], deadline)?;
        let opcode = OpCode::from_u32(u32::from_le_bytes(header[..4].try_into().unwrap()))
            .ok_or(DiscordError::Conversion)?;
        let length = u32::from_le_bytes(header[4..].try_into().unwrap()) as usize;
        if length > MAX_RPC_MESSAGE_SIZE {
            return Err(DiscordError::HeaderLength);
        }
        let mut bytes = vec![0; length];
        self.finish_read(&mut bytes, deadline)?;
        let payload = String::from_utf8(bytes).map_err(|_| DiscordError::Conversion)?;
        Ok(Message { opcode, payload })
    }

    /// Finish a partially received frame before its bounded deadline.
    fn finish_read(&mut self, mut remaining: &mut [u8], deadline: Instant) -> Result<()> {
        while !remaining.is_empty() {
            if Instant::now() >= deadline {
                return Err(DiscordError::IoError(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "Discord IPC partial frame timed out",
                )));
            }
            match self.try_read(remaining) {
                Ok(0) => return Err(DiscordError::ConnectionClosed),
                Ok(n) => remaining = &mut remaining[n..],
                Err(error) if error.io_would_block() => thread::sleep(Duration::from_millis(2)),
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn try_read(&mut self, buf: &mut [u8]) -> Result<usize> {
        Ok(self.socket().read(buf)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Error, ErrorKind};

    struct FragmentedSocket {
        bytes: Cursor<Vec<u8>>,
        reads: usize,
    }
    impl Connection for FragmentedSocket {
        type Socket = Cursor<Vec<u8>>;
        fn socket(&mut self) -> &mut Self::Socket {
            &mut self.bytes
        }
        fn ipc_path() -> PathBuf {
            PathBuf::new()
        }
        fn connect_with_id(_: SocketId) -> Result<Self> {
            Err(DiscordError::NotStarted)
        }
        fn try_read(&mut self, buf: &mut [u8]) -> Result<usize> {
            self.reads += 1;
            if self.reads % 2 == 0 {
                return Err(Error::new(ErrorKind::WouldBlock, "fragment pending").into());
            }
            let n = buf.len().min(3);
            Ok(self.bytes.read(&mut buf[..n])?)
        }
    }
    #[test]
    fn receives_fragmented_header_and_payload_without_losing_bytes() {
        let expected = Message::new(
            OpCode::Frame,
            serde_json::json!({"nonce":"abc","cmd":"SET_ACTIVITY","data":{"state":"test"}}),
        )
        .unwrap();
        let mut socket = FragmentedSocket {
            bytes: Cursor::new(expected.encode().unwrap()),
            reads: 0,
        };
        assert_eq!(socket.recv().unwrap(), expected);
    }
    #[test]
    fn rejects_oversized_frame_without_allocating_payload() {
        let mut bytes = (OpCode::Frame as u32).to_le_bytes().to_vec();
        bytes.extend_from_slice(&((MAX_RPC_MESSAGE_SIZE + 1) as u32).to_le_bytes());
        let mut socket = FragmentedSocket {
            bytes: Cursor::new(bytes),
            reads: 0,
        };
        assert!(matches!(socket.recv(), Err(DiscordError::HeaderLength)));
    }
}
