#![cfg(test)]
//! The prefix adapter retries genuine I/O interruptions. A user cancellation is final.
use super::ProgressCancelReader;
use crate::xlsx::{LoadControl, delta::stream::xml_input, is_load_cancelled_err};
use std::io::{self, Cursor, Read};
use std::sync::atomic::Ordering;

struct Bounded<'a> {
    input: ProgressCancelReader<'a, Cursor<&'static [u8]>>,
    calls: usize,
    stop_at: usize,
    transient_at: usize,
}

impl Read for Bounded<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.calls += 1;
        if self.calls > 8 {
            return Err(io::Error::other("unexpected retry limit"));
        }
        if self.calls == self.stop_at {
            self.input.ctrl.cancel();
        }
        if self.calls == self.transient_at {
            return Err(io::ErrorKind::Interrupted.into());
        }
        self.input.read(buf)
    }
}

#[test]
fn m5p2b_166_cancel_during_part_prefix_is_terminal_but_interrupted_retries() {
    const PART: &str = "xl/worksheets/sheet1.xml";
    for xml in [&b"<worksheet/>"[..], &b"\xef\xbb\xbf<worksheet/>"[..]] {
        for (stop, transient) in [(0, 0), (0, 1), (1, 0), (2, 0)] {
            let control = LoadControl::new();
            let mut bounded = Bounded {
                input: ProgressCancelReader {
                    inner: Cursor::new(xml),
                    ctrl: &control,
                },
                calls: 0,
                stop_at: stop,
                transient_at: transient,
            };
            let result = xml_input(&mut bounded, PART, |input| {
                let mut data = Vec::new();
                input.read_to_end(&mut data)?;
                Ok(data)
            });
            let done = control.done.load(Ordering::Relaxed);
            if stop == 0 {
                let data = result.unwrap();
                assert!(data.ends_with(b"<worksheet/>"));
                assert_eq!(done, xml.len() as u64);
            } else {
                let err = result.unwrap_err();
                assert!(
                    is_load_cancelled_err(&err),
                    "stop={stop}, attempts={}, {err:#}",
                    bounded.calls
                );
                assert_eq!(bounded.calls, stop);
                assert_eq!(done, if stop == 1 { 0 } else { 2 });
            }
        }
    }
}
