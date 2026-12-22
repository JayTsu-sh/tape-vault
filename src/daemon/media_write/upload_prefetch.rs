//! Bounded read-ahead for immutable upload spools. The producer reads and
//! computes chunk digests while the drive worker writes the preceding bytes.
//! Only the drive worker can access the LTFS volume or issue a command.
use std::io::{self, Cursor, Read};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};

use super::{Result, TapeError, UploadChunkDigests, catalog_error};

const CHUNK_BYTES: usize = 2 * 1024 * 1024;
const PREFETCH_CHUNKS: usize = 2;
pub(super) const PREFETCH_MIN_BYTES: u64 = 4 * CHUNK_BYTES as u64;

struct PrefetchedReader {
    receiver: Receiver<Option<Vec<u8>>>,
    current: Cursor<Vec<u8>>,
    eof: bool,
}

impl Read for PrefetchedReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() || self.eof {
            return Ok(0);
        }
        let n = self.current.read(buffer)?;
        if n != 0 {
            return Ok(n);
        }
        match self.receiver.recv() {
            Ok(Some(bytes)) => {
                self.current = Cursor::new(bytes);
                self.current.read(buffer)
            }
            Ok(None) => {
                self.eof = true;
                Ok(0)
            }
            Err(_) => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "上传预读未完成",
            )),
        }
    }
}

fn produce<R: Read>(
    mut source: UploadChunkDigests<R>,
    sender: SyncSender<Option<Vec<u8>>>,
) -> Result<Vec<[u8; 32]>> {
    loop {
        let mut bytes = vec![0; CHUNK_BYTES];
        let mut filled = 0;
        while filled < bytes.len() {
            match source.read(&mut bytes[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
        }
        if filled == 0 {
            break;
        }
        bytes.truncate(filled);
        sender
            .send(Some(bytes))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "上传写带已停止"))?;
    }
    // EOF is an explicit success message, issued only once the exact source
    // length and chunk digests are verified. Disconnect is a read error.
    let digests = source
        .finish()
        .map_err(|error| catalog_error("确认上传分块摘要", error))?;
    sender
        .send(None)
        .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "上传写带已停止"))?;
    Ok(digests)
}

pub(super) fn append<R: Read + Send>(
    source: UploadChunkDigests<R>,
    write: impl FnOnce(&mut dyn Read) -> Result<u64>,
) -> Result<Vec<[u8; 32]>> {
    std::thread::scope(|scope| {
        let (sender, receiver) = sync_channel(PREFETCH_CHUNKS);
        let worker = std::thread::Builder::new()
            .name("ltfsd-upload-prefetch".into())
            .spawn_scoped(scope, move || produce(source, sender))?;
        let mut reader = PrefetchedReader {
            receiver,
            current: Cursor::new(Vec::new()),
            eof: false,
        };
        let append = write(&mut reader);
        let eof = reader.eof;
        // Never join a producer while retaining a full channel. Dropping the
        // receiver also stops any read-ahead after a device or authority error.
        drop(reader);
        let produced = worker
            .join()
            .unwrap_or_else(|_| Err(TapeError::Io(io::Error::other("上传预读线程异常退出"))));
        // Keep the device/authority failure even when cancellation also stops
        // the producer. A disconnected input instead reports the source error.
        match (append, produced) {
            (Err(TapeError::Io(error)), Err(source))
                if error.kind() == io::ErrorKind::UnexpectedEof =>
            {
                Err(source)
            }
            (Err(error), _) => Err(error),
            (Ok(_), _) if !eof => {
                Err(io::Error::new(io::ErrorKind::UnexpectedEof, "写带未消费完整上传正文").into())
            }
            (Ok(_), produced) => produced,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managed_catalog::ContentDigest;
    use sha2::{Digest, Sha256};

    #[test]
    fn prefetch_preserves_bytes_and_chunk_digests_across_partial_reads() {
        let input: Vec<_> = (0..PREFETCH_MIN_BYTES as usize + 17)
            .map(|n| (n % 251) as u8)
            .collect();
        let expected: Vec<[u8; 32]> = input
            .chunks(CHUNK_BYTES)
            .map(|chunk| Sha256::digest(chunk).into())
            .collect();
        let source = UploadChunkDigests::new(
            Cursor::new(&input),
            input.len() as u64,
            ContentDigest::Sha256(Sha256::digest(&input).into()),
        );
        let mut output = Vec::new();
        let digests = append(source, |reader| {
            let mut buffer = [0; 513];
            loop {
                let n = reader.read(&mut buffer)?;
                if n == 0 {
                    break;
                }
                output.extend_from_slice(&buffer[..n]);
            }
            Ok(output.len() as u64)
        })
        .unwrap();
        assert_eq!(output, input);
        assert_eq!(digests, expected);
    }

    #[test]
    fn prefetch_short_source_and_early_writer_failure_are_errors() {
        let source = || {
            UploadChunkDigests::new(
                Cursor::new(vec![0; PREFETCH_MIN_BYTES as usize]),
                PREFETCH_MIN_BYTES + 1,
                ContentDigest::Sha256([0; 32]),
            )
        };
        assert!(append(source(), |reader| Ok(io::copy(reader, &mut io::sink())?)).is_err());
        assert!(matches!(
            append(source(), |_reader| Err(TapeError::NotReady("失权".into()))),
            Err(TapeError::NotReady(_))
        ));
    }
}
