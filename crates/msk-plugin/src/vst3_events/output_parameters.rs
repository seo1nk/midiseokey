//! Writable VST3 output parameter queues backed by a shared, preallocated pool.

use std::cell::RefCell;
use std::ptr;
use std::sync::Arc;

use vst3::Steinberg::Vst::{
    IParamValueQueue, IParamValueQueueTrait, IParameterChanges, IParameterChangesTrait, ParamID,
    ParamValue, kNoParamId,
};
use vst3::Steinberg::{kInvalidArgument, kResultFalse, kResultOk, tresult};
use vst3::{Class, ComWrapper};

use crate::vst3_bridge::{
    DEFAULT_VST3_PARAM_QUEUE_CAPACITY, Vst3AudioParamEndpoint, Vst3ParamEdit,
};

const QUEUE_CAPACITY: usize = DEFAULT_VST3_PARAM_QUEUE_CAPACITY;
const POINT_CAPACITY: usize = 2048;

struct Point {
    offset: i32,
    value: ParamValue,
    next: Option<usize>,
}

struct Queue {
    id: ParamID,
    first: Option<usize>,
    last: Option<usize>,
    len: i32,
}

struct OutputData {
    queues: Vec<Queue>,
    points: Vec<Point>,
}

impl OutputData {
    fn add_point(&mut self, slot: usize, offset: i32, value: ParamValue) -> Option<i32> {
        let queue = self.queues.get_mut(slot)?;
        let mut index = 0;
        let mut previous = None;
        let mut next = queue.first;
        // Plugins usually add points chronologically. Appending and overwriting
        // the final point can both start at the end of the queue.
        if let Some(last) = queue
            .last
            .filter(|&last| self.points[last].offset <= offset)
        {
            index = queue.len - 1;
            next = Some(last);
        }
        while let Some(position) = next {
            let point = &mut self.points[position];
            if point.offset == offset {
                point.value = value;
                return Some(index);
            }
            if point.offset > offset {
                break;
            }
            previous = next;
            next = point.next;
            index += 1;
        }

        if self.points.len() == POINT_CAPACITY {
            return None;
        }
        let position = self.points.len();
        self.points.push(Point {
            offset,
            value,
            next,
        });
        if let Some(previous) = previous {
            self.points[previous].next = Some(position);
        } else {
            queue.first = Some(position);
        }
        if next.is_none() {
            queue.last = Some(position);
        }
        queue.len += 1;
        Some(index)
    }

    fn point(&self, slot: usize, index: i32) -> Option<&Point> {
        let queue = self.queues.get(slot)?;
        if !(0..queue.len).contains(&index) {
            return None;
        }
        let mut point = self.points.get(queue.first?)?;
        for _ in 0..index {
            point = self.points.get(point.next?)?;
        }
        Some(point)
    }
}

struct OutputQueue {
    data: Arc<RefCell<OutputData>>,
    slot: usize,
}

impl Class for OutputQueue {
    type Interfaces = (IParamValueQueue,);
}

impl IParamValueQueueTrait for OutputQueue {
    unsafe fn getParameterId(&self) -> ParamID {
        self.data
            .try_borrow()
            .ok()
            .and_then(|data| data.queues.get(self.slot).map(|queue| queue.id))
            .unwrap_or(kNoParamId)
    }

    unsafe fn getPointCount(&self) -> i32 {
        self.data
            .try_borrow()
            .ok()
            .and_then(|data| data.queues.get(self.slot).map(|queue| queue.len))
            .unwrap_or(0)
    }

    unsafe fn getPoint(&self, index: i32, offset: *mut i32, value: *mut ParamValue) -> tresult {
        if offset.is_null() || value.is_null() {
            return kInvalidArgument;
        }
        let Ok(data) = self.data.try_borrow() else {
            return kResultFalse;
        };
        let Some(point) = data.point(self.slot, index) else {
            return kInvalidArgument;
        };
        // SAFETY: The plugin supplies writable VST3 output references, checked for null.
        unsafe {
            offset.write(point.offset);
            value.write(point.value);
        }
        kResultOk
    }

    unsafe fn addPoint(&self, offset: i32, value: ParamValue, index: *mut i32) -> tresult {
        if index.is_null() || offset < 0 || !(0.0..=1.0).contains(&value) {
            return kInvalidArgument;
        }
        let Ok(mut data) = self.data.try_borrow_mut() else {
            return kResultFalse;
        };
        let Some(position) = data.add_point(self.slot, offset, value) else {
            return kResultFalse;
        };
        // SAFETY: The plugin supplies a writable VST3 output reference, checked for null.
        unsafe { index.write(position) };
        kResultOk
    }
}

struct OutputLists {
    queues: Vec<ComWrapper<OutputQueue>>,
    data: Arc<RefCell<OutputData>>,
}

impl OutputLists {
    fn queue_ptr(&self, index: usize) -> *mut IParamValueQueue {
        self.queues
            .get(index)
            .and_then(|queue| queue.as_com_ref::<IParamValueQueue>())
            .map_or(ptr::null_mut(), |queue| queue.as_ptr())
    }
}

impl Class for OutputLists {
    type Interfaces = (IParameterChanges,);
}

impl IParameterChangesTrait for OutputLists {
    unsafe fn getParameterCount(&self) -> i32 {
        self.data
            .try_borrow()
            .map_or(0, |data| data.queues.len() as i32)
    }

    unsafe fn getParameterData(&self, index: i32) -> *mut IParamValueQueue {
        let Ok(data) = self.data.try_borrow() else {
            return ptr::null_mut();
        };
        if index as usize >= data.queues.len() {
            return ptr::null_mut();
        }
        self.queue_ptr(index as usize)
    }

    unsafe fn addParameterData(
        &self,
        id: *const ParamID,
        index: *mut i32,
    ) -> *mut IParamValueQueue {
        if id.is_null() || index.is_null() {
            return ptr::null_mut();
        }
        // SAFETY: The plugin supplies a valid VST3 input reference, checked for null.
        let id = unsafe { id.read() };
        if id == kNoParamId {
            return ptr::null_mut();
        }
        let Ok(mut data) = self.data.try_borrow_mut() else {
            return ptr::null_mut();
        };
        let position = if let Some(position) = data.queues.iter().position(|queue| queue.id == id) {
            position
        } else if data.queues.len() < QUEUE_CAPACITY {
            let position = data.queues.len();
            data.queues.push(Queue {
                id,
                first: None,
                last: None,
                len: 0,
            });
            position
        } else {
            return ptr::null_mut();
        };
        // SAFETY: The plugin supplies a writable VST3 output reference, checked for null.
        unsafe { index.write(position as i32) };
        self.queue_ptr(position)
    }
}

/// VST3 output parameter lists and pending processor-to-controller updates.
pub(crate) struct BlockOutputs {
    lists: ComWrapper<OutputLists>,
    pending: Vec<Vst3ParamEdit>,
}

// SAFETY: The owning processor moves these lists to the audio thread before
// exposure. The plugin borrows the interfaces on that thread only for the
// synchronous process call. COM wrappers use atomic reference counts.
unsafe impl Send for BlockOutputs {}

impl BlockOutputs {
    #[expect(clippy::arc_with_non_send_sync)]
    pub(crate) fn new() -> Self {
        // COM wrappers share this data's lifetime. Access remains on the audio
        // thread and the atomic count also allows safe COM reference release.
        let data = Arc::new(RefCell::new(OutputData {
            queues: Vec::with_capacity(QUEUE_CAPACITY),
            points: Vec::with_capacity(POINT_CAPACITY),
        }));
        let queues = (0..QUEUE_CAPACITY)
            .map(|slot| {
                ComWrapper::new(OutputQueue {
                    data: Arc::clone(&data),
                    slot,
                })
            })
            .collect();
        Self {
            lists: ComWrapper::new(OutputLists { queues, data }),
            pending: Vec::with_capacity(QUEUE_CAPACITY),
        }
    }

    /// Clears the previous block and lends the interface for synchronous process().
    pub(crate) fn begin(&mut self) -> *mut IParameterChanges {
        let Ok(mut data) = self.lists.data.try_borrow_mut() else {
            return ptr::null_mut();
        };
        data.queues.clear();
        data.points.clear();
        self.lists
            .as_com_ref::<IParameterChanges>()
            .map_or(ptr::null_mut(), |list| list.as_ptr())
    }

    /// Sends each parameter's last point in sample order to its controller.
    /// Coalesces unsent values if the bridge is full, up to QUEUE_CAPACITY IDs.
    pub(crate) fn finish(&mut self, endpoint: &mut Vst3AudioParamEndpoint) {
        let Ok(mut data) = self.lists.data.try_borrow_mut() else {
            return;
        };
        for queue in &data.queues {
            let Some(point) = queue.last.and_then(|index| data.points.get(index)) else {
                continue;
            };
            let edit = Vst3ParamEdit::new(queue.id, point.value, point.offset as u32);
            if self.pending.is_empty() && endpoint.push_output_param(edit) {
                continue;
            }
            if let Some(pending) = self
                .pending
                .iter_mut()
                .find(|item| item.param_id == queue.id)
            {
                *pending = edit;
            } else if self.pending.len() < QUEUE_CAPACITY {
                self.pending.push(edit);
            }
        }
        data.queues.clear();
        data.points.clear();

        let sent = self
            .pending
            .iter()
            .take_while(|&&edit| endpoint.push_output_param(edit))
            .count();
        self.pending.drain(..sent);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vst3_bridge::create_vst3_param_bridge;
    use vst3::ComRef;

    #[test]
    fn plugin_writes_sorted_points_and_controller_receives_only_the_latest()
    -> Result<(), &'static str> {
        let mut output = BlockOutputs::new();
        let (mut ui, mut audio) = create_vst3_param_bridge(16);
        // SAFETY: The list and queue pointers are borrowed from the live output
        // adapter for one simulated synchronous process call.
        unsafe {
            let params =
                ComRef::from_raw(output.begin()).ok_or("missing VST3 parameter interface")?;
            let mut queue_index = -1;
            let queue_ptr = params.addParameterData(&7, &mut queue_index);
            assert_eq!(queue_index, 0);
            assert_eq!(params.addParameterData(&7, &mut queue_index), queue_ptr);
            assert_eq!(params.getParameterData(queue_index), queue_ptr);
            let queue = ComRef::from_raw(queue_ptr).ok_or("missing VST3 parameter interface")?;
            assert_eq!(queue.getParameterId(), 7);
            for (offset, value, expected_index) in
                [(12, 0.5, 0), (2, 0.3, 0), (12, 0.9, 1), (8, 0.2, 1)]
            {
                let mut index = -1;
                assert_eq!(queue.addPoint(offset, value, &mut index), kResultOk);
                assert_eq!(index, expected_index);
            }
            assert_eq!(queue.getPointCount(), 3);
            for (index, expected) in [(2, 0.3), (8, 0.2), (12, 0.9)].into_iter().enumerate() {
                let mut offset = -1;
                let mut value = -1.0;
                assert_eq!(
                    queue.getPoint(index as i32, &mut offset, &mut value),
                    kResultOk
                );
                assert_eq!((offset, value), expected);
            }
            let empty_queue = params.addParameterData(&9, &mut queue_index);
            assert!(!empty_queue.is_null());
            assert_eq!(queue_index, 1);
            assert_eq!(params.getParameterCount(), 2);
        }
        output.finish(&mut audio);
        let mut updates = Vec::new();
        assert_eq!(ui.drain_audio_updates(&mut updates), 1);
        assert_eq!(updates, [Vst3ParamEdit::new(7, 0.9, 12)]);

        // SAFETY: begin returns a fresh borrowing of the same live COM interface.
        let params =
            unsafe { ComRef::from_raw(output.begin()).ok_or("missing VST3 parameter interface")? };
        assert_eq!(unsafe { params.getParameterCount() }, 0);
        Ok(())
    }

    #[test]
    fn plugin_output_respects_the_shared_capacity() -> Result<(), &'static str> {
        let mut output = BlockOutputs::new();
        // SAFETY: The output list and queues are alive for the simulated process call.
        unsafe {
            let params =
                ComRef::from_raw(output.begin()).ok_or("missing VST3 parameter interface")?;
            let mut index = -1;
            let mut point_index = -1;
            for id in 0..QUEUE_CAPACITY as u32 {
                let queue = ComRef::from_raw(params.addParameterData(&id, &mut index))
                    .ok_or("missing VST3 parameter interface")?;
                assert_eq!(index, id as i32);
                for offset in 0..(POINT_CAPACITY / QUEUE_CAPACITY) as i32 {
                    assert_eq!(queue.addPoint(offset, 0.5, &mut point_index), kResultOk);
                }
            }
            assert!(
                params
                    .addParameterData(&(QUEUE_CAPACITY as u32), &mut index)
                    .is_null()
            );
            let queue = ComRef::from_raw(params.getParameterData(0))
                .ok_or("missing VST3 parameter interface")?;
            assert_eq!(queue.addPoint(17, 1.0, &mut point_index), kResultFalse);
            // A point already in the queue can be overwritten when the pool is full.
            assert_eq!(queue.addPoint(2, 1.0, &mut point_index), kResultOk);
            assert_eq!(point_index, 2);
            assert_eq!(
                queue.addPoint(3, f64::NAN, &mut point_index),
                kInvalidArgument
            );
        }
        Ok(())
    }

    #[test]
    fn buffered_feedback_coalesces_updates_while_ui_bridge_is_full() -> Result<(), &'static str> {
        let mut output = BlockOutputs::new();
        let (mut ui, mut audio) = create_vst3_param_bridge(16);
        for id in 0..16 {
            assert!(audio.push_output_param(Vst3ParamEdit::new(id, 1.0, 0)));
        }

        for (offset, value) in [(100, 0.25), (10, 0.75)] {
            // SAFETY: The output list and queues are alive for the simulated process call.
            unsafe {
                let params =
                    ComRef::from_raw(output.begin()).ok_or("missing VST3 parameter interface")?;
                let mut index = -1;
                let queue = ComRef::from_raw(params.addParameterData(&42, &mut index))
                    .ok_or("missing VST3 parameter interface")?;
                assert_eq!(queue.addPoint(offset, value, &mut index), kResultOk);
            }
            output.finish(&mut audio);
        }
        let mut updates = Vec::new();
        assert_eq!(ui.drain_audio_updates(&mut updates), 16);
        updates.clear();

        output.begin();
        output.finish(&mut audio);
        assert_eq!(ui.drain_audio_updates(&mut updates), 1);
        assert_eq!(updates, [Vst3ParamEdit::new(42, 0.75, 10)]);
        Ok(())
    }
}
