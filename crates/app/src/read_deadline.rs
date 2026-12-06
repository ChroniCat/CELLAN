//! A socket timeout limits one read. A handshake or HTTP header has one budget
//! across all reads, including a final chunk arriving after the deadline.
use std::borrow::Borrow;
use std::io::{self, BufRead, BufReader, Read};
use std::net::TcpStream;
use std::time::{Duration, Instant};

pub(crate) struct DeadlineReader<'a, R> {
    reader: &'a mut BufReader<R>,
    deadline: Instant,
}

impl<'a, R: Read + Borrow<TcpStream>> DeadlineReader<'a, R> {
    pub(crate) fn new(reader: &'a mut BufReader<R>, deadline: Instant) -> Self {
        Self { reader, deadline }
    }
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| io::ErrorKind::TimedOut.into())
}

impl<R: Read + Borrow<TcpStream>> BufRead for DeadlineReader<'_, R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        let left = remaining(self.deadline)?;
        if self.reader.buffer().is_empty() {
            self.reader
                .get_ref()
                .borrow()
                .set_read_timeout(Some(left))?;
        }
        let buf = self.reader.fill_buf()?;
        remaining(self.deadline)?;
        Ok(buf)
    }

    fn consume(&mut self, n: usize) {
        self.reader.consume(n);
    }
}

impl<R: Read + Borrow<TcpStream>> Read for DeadlineReader<'_, R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let n = self.fill_buf()?.read(out)?;
        self.consume(n);
        Ok(n)
    }
}

#[cfg(test)]
pub(crate) fn slow_line() -> (BufReader<TcpStream>, Instant, std::thread::JoinHandle<()>) {
    use std::io::Write;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut sender = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (rx, _) = listener.accept().unwrap();
    sender.write_all(b"first").unwrap();
    let mut reader = BufReader::new(rx);
    assert_eq!(reader.fill_buf().unwrap()[0], b'f');
    let deadline = Instant::now() + Duration::from_millis(300);
    let writer = std::thread::spawn(move || {
        // Every gap is shorter than the initial timeout, the whole line is not.
        for byte in b"abcdef\n" {
            std::thread::sleep(Duration::from_millis(80));
            if sender.write_all(&[*byte]).is_err() {
                break;
            }
        }
    });
    (reader, deadline, writer)
}
