//! In-memory component state handoff for split VST3 controllers.

#![expect(unsafe_code, reason = "VST3 state streams use native COM buffers")]

use crate::PluginError;
use std::ffi::c_void;
use std::ptr;
use std::sync::Mutex;

use vst3::Steinberg::Vst::{IComponent, IComponentTrait, IEditController, IEditControllerTrait};
use vst3::Steinberg::{
    IBStream, IBStreamTrait, kInternalError, kInvalidArgument, kOutOfMemory, kResultOk, tresult,
};
use vst3::{Class, ComPtr, ComWrapper};

// Initial synchronization runs on the UI thread. Bound the snapshot even
// if a plugin supplies an invalid size or writes without honoring failures.
const MAX_STATE_BYTES: usize = 64 * 1024 * 1024;
// The SDK uses unsigned seek modes on macOS and signed ones on Windows.
#[cfg(windows)]
use vst3::Steinberg::IBStream_::IStreamSeekMode_::{
    kIBSeekCur as SEEK_CUR, kIBSeekEnd as SEEK_END, kIBSeekSet as SEEK_SET,
};
#[cfg(target_os = "macos")]
use vst3::Steinberg::IBStream_::IStreamSeekMode_::{kIBSeekCur, kIBSeekEnd, kIBSeekSet};
#[cfg(target_os = "macos")]
const SEEK_SET: i32 = kIBSeekSet as i32;
#[cfg(target_os = "macos")]
const SEEK_CUR: i32 = kIBSeekCur as i32;
#[cfg(target_os = "macos")]
const SEEK_END: i32 = kIBSeekEnd as i32;

#[derive(Default)]
struct State {
    bytes: Vec<u8>,
    cursor: usize,
    write_failure: Option<tresult>,
}

impl State {
    fn resize(&mut self, end: usize) -> Result<(), tresult> {
        if end > MAX_STATE_BYTES {
            return Err(kOutOfMemory);
        }
        if end > self.bytes.capacity() {
            let capacity = end.max((self.bytes.capacity() * 2).min(MAX_STATE_BYTES));
            self.bytes
                .try_reserve_exact(capacity - self.bytes.len())
                .map_err(|_| kOutOfMemory)?;
        }
        if end > self.bytes.len() {
            self.bytes.resize(end, 0);
        }
        Ok(())
    }
}

#[derive(Default)]
struct MemoryStream(Mutex<State>);

impl Class for MemoryStream {
    type Interfaces = (IBStream,);
}

impl IBStreamTrait for MemoryStream {
    unsafe fn read(&self, buffer: *mut c_void, count: i32, read: *mut i32) -> tresult {
        if !read.is_null() {
            // SAFETY: The optional output must be writable when supplied by the caller.
            unsafe { read.write(0) };
        }
        if count < 0 || (count > 0 && buffer.is_null()) {
            return kInvalidArgument;
        }
        let Ok(mut state) = self.0.lock() else {
            return kInternalError;
        };
        let size = (count as usize).min(state.bytes.len().saturating_sub(state.cursor));
        if size > 0 {
            let start = state.cursor;
            // SAFETY: The source range is inside the private Vec. A non-null caller
            // destination must point to count writable bytes and cannot alias this Vec.
            unsafe {
                ptr::copy_nonoverlapping(state.bytes.as_ptr().add(start), buffer.cast(), size);
            }
            state.cursor += size;
        }
        if !read.is_null() {
            // SAFETY: The optional output pointer was checked above.
            unsafe { read.write(size as i32) };
        }
        kResultOk
    }

    unsafe fn write(&self, buffer: *mut c_void, count: i32, written: *mut i32) -> tresult {
        if !written.is_null() {
            // SAFETY: The optional output must be writable when supplied by the caller.
            unsafe { written.write(0) };
        }
        let Ok(mut state) = self.0.lock() else {
            return kInternalError;
        };
        if count < 0 || (count > 0 && buffer.is_null()) {
            state.write_failure = Some(kInvalidArgument);
            return kInvalidArgument;
        }
        if count == 0 {
            return kResultOk;
        }
        let start = state.cursor;
        let end = start + count as usize;
        if let Err(result) = state.resize(end) {
            state.write_failure = Some(result);
            return result;
        }
        // SAFETY: The allocated destination range contains count bytes. A non-null caller
        // source must supply that many readable bytes and cannot alias the private Vec.
        unsafe {
            ptr::copy_nonoverlapping(
                buffer.cast(),
                state.bytes.as_mut_ptr().add(start),
                count as usize,
            );
        }
        state.cursor = end;
        if !written.is_null() {
            // SAFETY: The optional output pointer was checked above.
            unsafe { written.write(count) };
        }
        kResultOk
    }

    unsafe fn seek(&self, position: i64, mode: i32, result: *mut i64) -> tresult {
        let Ok(mut state) = self.0.lock() else {
            return kInternalError;
        };
        let base = match mode {
            SEEK_SET => 0,
            SEEK_CUR => state.cursor as i64,
            SEEK_END => state.bytes.len() as i64,
            _ => return kInvalidArgument,
        };
        let Some(position) = base.checked_add(position) else {
            return kInvalidArgument;
        };
        if !(0..=MAX_STATE_BYTES as i64).contains(&position) {
            return kInvalidArgument;
        }
        state.cursor = position as usize;
        if !result.is_null() {
            // SAFETY: The optional output must be writable when supplied by the caller.
            unsafe { result.write(position) };
        }
        kResultOk
    }

    unsafe fn tell(&self, position: *mut i64) -> tresult {
        if position.is_null() {
            return kInvalidArgument;
        }
        let Ok(state) = self.0.lock() else {
            return kInternalError;
        };
        // SAFETY: The non-null output must point to a writable int64.
        unsafe { position.write(state.cursor as i64) };
        kResultOk
    }
}

/// Gives an initialized split controller its component's current state on the UI thread.
pub(crate) fn sync_controller(
    component: &ComPtr<IComponent>,
    controller: &ComPtr<IEditController>,
) -> Result<(), PluginError> {
    let stream = ComWrapper::new(MemoryStream::default());
    let interface = stream
        .as_com_ref::<IBStream>()
        .ok_or_else(|| PluginError::Vst3Host(String::from("Could not create the state stream")))?;
    let pointer = interface.as_ptr();

    // SAFETY: The host owns both initialized COM objects and the stream on
    // this thread. The stream stays alive across the synchronous state calls.
    let captured = unsafe { component.getState(pointer) };
    let write_failure = stream
        .0
        .lock()
        .map_or(Some(kInternalError), |state| state.write_failure);
    if let Some(failure) = write_failure {
        return Err(PluginError::Vst3Host(format!(
            "Could not write component state to the bounded stream (VST3 result {failure})"
        )));
    }
    check_state_result("IComponent::getState", captured)?;
    // SAFETY: The same live stream can be rewound before it is handed to the controller.
    check_state_result("IBStream::seek", unsafe {
        interface.seek(0, SEEK_SET, ptr::null_mut())
    })?;
    // SAFETY: The controller receives the live, rewound stream from the component.
    check_state_result("IEditController::setComponentState", unsafe {
        controller.setComponentState(pointer)
    })
}

fn check_state_result(operation: &str, result: tresult) -> Result<(), PluginError> {
    if result == kResultOk {
        Ok(())
    } else {
        Err(PluginError::Vst3Host(format!(
            "{operation} failed with VST3 result {result}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn com_stream_round_trips_bytes_and_reads_partially_at_end_of_stream() -> Result<(), PluginError>
    {
        let wrapper = ComWrapper::new(MemoryStream::default());
        let stream = wrapper.as_com_ref::<IBStream>().ok_or_else(|| {
            PluginError::Vst3Host(String::from("Test stream does not expose IBStream"))
        })?;
        let mut input = [7_u8, 8, 9];
        let mut read = 0;
        let mut written = 0;
        let mut output = [0_u8; 5];
        // SAFETY: All buffers and outputs live for the synchronous COM calls.
        unsafe {
            assert_eq!(
                stream.write(input.as_mut_ptr().cast(), 3, &mut written),
                kResultOk
            );
            assert_eq!(written, 3);
            assert_eq!(stream.seek(0, SEEK_SET, ptr::null_mut()), kResultOk);
            assert_eq!(
                stream.read(output.as_mut_ptr().cast(), 5, &mut read),
                kResultOk
            );
            assert_eq!(read, 3);
            assert_eq!(output, [7, 8, 9, 0, 0]);
            assert_eq!(
                stream.read(output.as_mut_ptr().cast(), 5, &mut read),
                kResultOk
            );
            assert_eq!(read, 0);
        }
        Ok(())
    }

    #[test]
    fn relative_seek_supports_overwrite_and_zero_fills_a_gap() {
        let stream = MemoryStream::default();
        let mut bytes = [1_u8, 2, 3];
        let mut patch = 4_u8;
        let mut position = -1;
        let mut result = [0xFF_u8; 6];
        // SAFETY: All buffers and outputs live for the synchronous calls.
        unsafe {
            assert_eq!(
                stream.write(bytes.as_mut_ptr().cast(), 3, ptr::null_mut()),
                kResultOk
            );
            assert_eq!(stream.seek(-1, SEEK_CUR, &mut position), kResultOk);
            assert_eq!(position, 2);
            assert_eq!(
                stream.write(ptr::from_mut(&mut patch).cast(), 1, ptr::null_mut()),
                kResultOk
            );
            assert_eq!(stream.seek(2, SEEK_END, &mut position), kResultOk);
            assert_eq!(position, 5);
            assert_eq!(
                stream.write(bytes.as_mut_ptr().cast(), 1, ptr::null_mut()),
                kResultOk
            );
            assert_eq!(stream.tell(&mut position), kResultOk);
            assert_eq!(position, 6);
            assert_eq!(stream.seek(0, SEEK_SET, ptr::null_mut()), kResultOk);
            assert_eq!(
                stream.read(result.as_mut_ptr().cast(), 6, ptr::null_mut()),
                kResultOk
            );
        }
        assert_eq!(result, [1, 2, 4, 0, 0, 1]);
    }

    #[test]
    fn rejects_invalid_and_oversized_operations_without_allocating_state() {
        let stream = MemoryStream::default();
        let mut written = -1;
        let mut byte = 1_u8;
        let mut position = -1;
        // SAFETY: All non-null buffers and outputs live for the synchronous calls.
        unsafe {
            assert_eq!(
                stream.read(ptr::null_mut(), 1, ptr::null_mut()),
                kInvalidArgument
            );
            assert_eq!(stream.read(ptr::null_mut(), 0, ptr::null_mut()), kResultOk);
            assert_eq!(
                stream.write(ptr::null_mut(), -1, ptr::null_mut()),
                kInvalidArgument
            );
            assert_eq!(stream.seek(0, -1, ptr::null_mut()), kInvalidArgument);
            assert_eq!(stream.seek(-1, SEEK_END, ptr::null_mut()), kInvalidArgument);
            assert_eq!(
                stream.seek(MAX_STATE_BYTES as i64 + 1, SEEK_SET, ptr::null_mut()),
                kInvalidArgument
            );
            assert_eq!(
                stream.seek(MAX_STATE_BYTES as i64, SEEK_SET, ptr::null_mut()),
                kResultOk
            );
            assert_eq!(
                stream.seek(i64::MAX, SEEK_CUR, ptr::null_mut()),
                kInvalidArgument
            );
            assert_eq!(
                stream.write(ptr::from_mut(&mut byte).cast(), 1, &mut written),
                kOutOfMemory
            );
            assert_eq!(written, 0);
            assert_eq!(stream.tell(&mut position), kResultOk);
        }
        assert_eq!(position, MAX_STATE_BYTES as i64);
        assert!(stream.0.lock().is_ok_and(|state| {
            state.bytes.capacity() == 0 && state.write_failure == Some(kOutOfMemory)
        }));
    }
}
