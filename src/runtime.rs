//! Heap and GC for calamars

use std::{ops::Not, ptr::NonNull};

use ccore::{
    Identifier,
    ids::{self, MemLayoutId},
};

use crate::layout::LayoutArena;

#[repr(i32)]
#[derive(Debug)]
pub enum RuntimeError {
    /// When allocating, either the comp size or the runtime size must be set
    AllocaSizeNeeded = 1,
    ReadNullPtr,
    NthFieldOutOfBounds,
    /// This should never happen - we should ensure in compile time
    InvalidMemLayout,
    AllocatedNullPtr,
    LayoutIssue,
}

pub type RuntimeRes<A> = Result<A, RuntimeError>;

#[derive(Default, PartialEq, Eq)]
pub enum SweepState {
    // We need the default state to be marked so that if we run the GC right
    // after allocating a new object we dont instantly delete it.
    #[default]
    Marked,
    Unmarked,
}

pub struct ObjectHeader {
    sweep_state: SweepState,
    memlayout_id: ids::MemLayoutId,
    total_bytes: usize,
    payload_offset: usize,
}

/// A wrapper around the memory that represented a heap object.
///
/// The memory is structured as: [ HEADER | PADDING? | PAYLOAD_MEMORY ]
pub type HeapObject = NonNull<ObjectHeader>;

pub fn allocate_struct(
    memlayout_id: ids::MemLayoutId,
    layout_arena: &LayoutArena,
) -> Result<NonNull<ObjectHeader>, RuntimeError> {
    _allocate_object(memlayout_id, layout_arena, None)
}

pub fn allocate_runtime(
    memlayout_id: ids::MemLayoutId,
    layout_arena: &LayoutArena,
    size: usize,
) -> Result<NonNull<ObjectHeader>, RuntimeError> {
    _allocate_object(memlayout_id, layout_arena, Some(size))
}

pub fn _payload_offset(
    memlayout_id: ids::MemLayoutId,
    layout_arena: &LayoutArena,
    payload_runtime_size: Option<usize>,
) -> RuntimeRes<(std::alloc::Layout, usize)> {
    let layout = layout_arena
        .get(memlayout_id.inner_id())
        .ok_or(RuntimeError::InvalidMemLayout)?;
    // if we have set both, then we are going very wrong somewhere...
    debug_assert!((layout.comp_size.is_some() && payload_runtime_size.is_some()).not());
    let payload_size = layout
        .comp_size
        .or(payload_runtime_size)
        .ok_or(RuntimeError::AllocaSizeNeeded)?;
    let header_layout = std::alloc::Layout::new::<ObjectHeader>();
    let payload_layout = std::alloc::Layout::from_size_align(payload_size, layout.alignment)
        .map_err(|_err| RuntimeError::LayoutIssue)?;
    header_layout
        .extend(payload_layout)
        .map_err(|_err| RuntimeError::LayoutIssue)
}

pub fn _allocate_object(
    memlayout_id: ids::MemLayoutId,
    layout_arena: &LayoutArena,
    payload_runtime_size: Option<usize>,
) -> RuntimeRes<HeapObject> {
    let (layout, payload_offset) =
        _payload_offset(memlayout_id, layout_arena, payload_runtime_size)?;
    let header = ObjectHeader {
        sweep_state: SweepState::default(),
        memlayout_id,
        total_bytes: layout.size(),
        payload_offset,
    };
    let non_null_header = unsafe {
        // this is safe since we know that the alignment must be a power of two
        let mem = std::alloc::alloc(layout) as *mut ObjectHeader;
        if mem.is_null() {
            return Err(RuntimeError::AllocatedNullPtr);
        }
        std::ptr::write(mem, header);
        std::ptr::NonNull::new_unchecked(mem)
    };
    Ok(HeapObject::from(non_null_header))
}

/// # Safety
/// Requires:
/// - memlayout_id to be a valid id
/// - pointer to be vali
pub unsafe extern "C" fn cm_allocate_object(
    memlayout_id: i32,
    layout_arena: *const LayoutArena,
    payload_runtime_size: i32,
    // If there is no error, then this will be filled
    out_object: *mut *mut ObjectHeader,
) -> i32 {
    let payload_runtime_size = if payload_runtime_size >= 0 {
        Some(payload_runtime_size as usize)
    } else {
        None
    };
    let memlayout_id = MemLayoutId::from(memlayout_id as usize);
    let obj = unsafe { _allocate_object(memlayout_id, &(*layout_arena), payload_runtime_size) };
    match obj {
        Ok(allocate_obj) => {
            unsafe { out_object.write(allocate_obj.as_ptr()) };
            0
        }
        Err(err) => err as i32,
    }
}
