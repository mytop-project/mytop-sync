//! A stream the program opened, read and written through its callbacks (`onii_sync_stream_new`).

use std::ffi::c_void;
use std::io;

use crate::OniiSyncDropFn;

type ReadFn = unsafe extern "C" fn(ctx: *mut c_void, buf: *mut u8, cap: usize) -> i64;
type WriteFn = unsafe extern "C" fn(ctx: *mut c_void, data: *const u8, len: usize) -> i64;

/// The program's stream. Its callbacks run on the thread that uses it.
pub struct CStream {
    read: ReadFn,
    write: WriteFn,
    ctx: *mut c_void,
    drop: OniiSyncDropFn,
}

// The program promised (onii_sync_stream_new's contract) that its callbacks work from the thread that uses the
// stream; only one thread uses it at a time, behind the handle's lock or inside one call.
unsafe impl Send for CStream {}

impl CStream {
    pub(crate) fn new(read: ReadFn, write: WriteFn, ctx: *mut c_void, drop: OniiSyncDropFn) -> Self {
        CStream { read, write, ctx, drop }
    }
}

impl io::Read for CStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let n = unsafe { (self.read)(self.ctx, buf.as_mut_ptr(), buf.len()) };
        if n < 0 {
            return Err(io::Error::other("the program's stream failed while reading"));
        }
        Ok((n as usize).min(buf.len()))
    }
}

impl io::Write for CStream {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        let n = unsafe { (self.write)(self.ctx, data.as_ptr(), data.len()) };
        if n < 0 {
            return Err(io::Error::other("the program's stream failed while writing"));
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "the program's stream took nothing"));
        }
        Ok((n as usize).min(data.len()))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for CStream {
    fn drop(&mut self) {
        if let Some(drop) = self.drop {
            unsafe { drop(self.ctx) }
        }
    }
}
