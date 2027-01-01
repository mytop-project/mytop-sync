//! Raw bindings to libonii-sync's C interface, matching abi/onii-sync.h (the checked-in ABI spec,
//! mytop-project/tracker#1041). Each function's contract is the header's comment for it; the safe wrapper is
//! onii-sync-rs. The abi workflow checks these names against abi/onii-sync.symbols.
#![no_std]

use core::ffi::{c_char, c_void};

pub const ONII_SYNC_OK: i32 = 0;
pub const ONII_SYNC_ERR_ARGUMENT: i32 = -1;
pub const ONII_SYNC_ERR_UNKNOWN_METHOD: i32 = -2;
pub const ONII_SYNC_ERR_FAILED: i32 = -3;
pub const ONII_SYNC_ERR_CANCELLED: i32 = -4;
pub const ONII_SYNC_ERR_INTERNAL: i32 = -5;
pub const ONII_SYNC_UNSUPPORTED: i32 = -6;

/// Bytes the library allocated; give them back with [`onii_sync_buf_free`].
#[repr(C)]
pub struct OniiSyncBuf {
    pub ptr: *mut u8,
    pub len: usize,
    pub cap: usize,
}

pub type OniiSyncHostFn =
    Option<unsafe extern "C" fn(ctx: *mut c_void, method: *const c_char, params: *const u8, len: usize, reply: *mut OniiSyncBuf) -> i32>;
pub type OniiSyncReadFn = Option<unsafe extern "C" fn(ctx: *mut c_void, buf: *mut u8, cap: usize) -> i64>;
pub type OniiSyncWriteFn = Option<unsafe extern "C" fn(ctx: *mut c_void, data: *const u8, len: usize) -> i64>;
pub type OniiSyncDropFn = Option<unsafe extern "C" fn(ctx: *mut c_void)>;
pub type OniiSyncEventFn = Option<unsafe extern "C" fn(ctx: *mut c_void, event: *const c_char, json: *const u8, len: usize)>;

extern "C" {
    pub fn onii_sync_buf_free(buf: OniiSyncBuf);
    pub fn onii_sync_buf_set(out: *mut OniiSyncBuf, data: *const u8, len: usize) -> i32;
    pub fn onii_sync_call(method: *const c_char, params: *const u8, len: usize, out: *mut OniiSyncBuf) -> i32;
    pub fn onii_sync_call_events(
        method: *const c_char,
        params: *const u8,
        len: usize,
        events: OniiSyncEventFn,
        ctx: *mut c_void,
        out: *mut OniiSyncBuf,
    ) -> i32;
    pub fn onii_sync_has_method(method: *const c_char) -> i32;
    pub fn onii_sync_host_new(answer: OniiSyncHostFn, ctx: *mut c_void, drop: OniiSyncDropFn, out: *mut u64) -> i32;
    pub fn onii_sync_release(handle: u64);
    pub fn onii_sync_stream_new(read: OniiSyncReadFn, write: OniiSyncWriteFn, ctx: *mut c_void, drop: OniiSyncDropFn, out: *mut u64)
        -> i32;
    pub fn onii_sync_version() -> u32;
}
