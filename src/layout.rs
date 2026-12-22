//! References:
//! - https://doc.rust-lang.org/reference/dynamically-sized-types.html

use ccore::{global, ids};
use crate::utils::next_aligned_addr;

pub(crate) type LayoutArena = Box<[MemLayout]>;

pub struct FieldMemInfo {
    /// size in bytes
    pub size: usize,
    /// alignment in bytes
    pub align: usize,
    pub is_pointer: bool,
}

/// A descriptor table for memory layouts
pub struct MemLayout {
    /// Total size
    ///
    /// If this memlayout contains sub elements (i.e. a struct) and there is padding
    /// between them, then this padding will be part of this size, padding between
    /// the header and the object will not be part of this size.
    ///
    /// If the size is not know at compile time, then we will set this to None.
    pub comp_size: Option<usize>,
    pub alignment: usize,
    /// Memory information about each of the fields
    pub field_info: Box<[FieldMemInfo]>,
    //// The offset of each of the fields
    pub offsets: Box<[usize]>,
}

impl MemLayout {
    pub fn new(
        comp_size: Option<usize>,
        alignment: usize,
        field_info: Box<[FieldMemInfo]>,
        offsets: Box<[usize]>,
    ) -> Self {
        debug_assert!(alignment.is_power_of_two());
        Self {
            comp_size,
            alignment,
            field_info,
            offsets,
        }
    }

    pub fn string() -> Self {
        Self {
            comp_size: None,
            alignment: 8,
            field_info: Box::new([]),
            offsets: Box::new([]),
        }
    }
}

pub struct MemLayoutGenerator<'a> {
    target_alignment: usize,
    type_db: &'a global::TypeDb<'a>,
}

impl<'a> MemLayoutGenerator<'a> {
    pub fn new(target_alignment: usize, type_db: &'a global::TypeDb<'a>) -> Self {
        Self { target_alignment, type_db }
    }

    fn struct_alignment(&self, s_id: ids::DStructId) -> usize {
        let struct_info = self.type_db.struct_defs.get_unchecked(s_id);
        struct_info
            .fields
            .iter()
            .map(|field| self.field_type_alignment(field.ty))
            .max()
            // in case that there are no parameters
            .unwrap_or(1)
    }

    fn field_type_alignment(&self, field_type_id: ids::TypeId) -> usize {
        match self.type_db.get_type_unchecked(field_type_id) {
            ccore::types::Type::Error => unreachable!(
                "Error types should not make it past the front end without compilation halting"
            ),
            ccore::types::Type::Unit => 1,
            ccore::types::Type::Char | ccore::types::Type::Boolean => 1,
            ccore::types::Type::Integer | ccore::types::Type::Float => 8,
            // any time that a field is a pointer, we are going to align the pointer with the target alignment
            ccore::types::Type::Array(_)
            | ccore::types::Type::Function { .. }
            | ccore::types::Type::Structure(_)
            | ccore::types::Type::String => self.target_alignment,
        }
    }

    fn field_type_size(&self, field_type_id: ids::TypeId) -> usize {
        match self.type_db.get_type_unchecked(field_type_id) {
            ccore::types::Type::Error => unreachable!(
                "Error types should not make it past the front end without compilation halting"
            ),
            ccore::types::Type::Unit => 0,
            ccore::types::Type::Char | ccore::types::Type::Boolean => 1,
            ccore::types::Type::Integer | ccore::types::Type::Float => 8,
            // any time that a field is a pointer, it will take up a pointers worth of space
            ccore::types::Type::Array(_)
            | ccore::types::Type::Function { .. }
            | ccore::types::Type::Structure(_)
            | ccore::types::Type::String => self.target_alignment,
        }
    }

    fn field_type_is_ptr(&self, field_type_id: ids::TypeId) -> bool {
        match self.type_db.get_type_unchecked(field_type_id) {
            ccore::types::Type::Error => unreachable!(
                "Error types should not make it past the front end without compilation halting"
            ),
            ccore::types::Type::Unit
            | ccore::types::Type::Boolean
            | ccore::types::Type::Char
            | ccore::types::Type::Integer
            | ccore::types::Type::Float => false,
            // any time that a field is a pointer, it will take up a pointers worth of space
            ccore::types::Type::Array(_)
            | ccore::types::Type::Function { .. }
            | ccore::types::Type::Structure(_)
            | ccore::types::Type::String => true,
        }
    }

    pub fn gen_struct_layout(&self, sid: ids::DStructId) -> MemLayout {
        let struct_info = self.type_db.struct_defs.get_unchecked(sid);

        let mut offset = 0;

        let mut fields_info = Vec::with_capacity(struct_info.fields.len());
        let mut offsets = Vec::with_capacity(struct_info.fields.len());

        for field_ty in struct_info.fields.iter().map(|st| st.ty) {
            let needed_alg = self.field_type_alignment(field_ty);
            let size = self.field_type_size(field_ty);
            let is_pointer = self.field_type_is_ptr(field_ty);
            offset = next_aligned_addr(offset, needed_alg);

            let field_info = FieldMemInfo {
                size,
                align: needed_alg,
                is_pointer,
            };

            offsets.push(offset);
            fields_info.push(field_info);

            offset += size;
        }
        // the total size is the offset of the last field, plus its
        // size. Since we added the size to the offset at the end of
        // the for loop, we can use it at the total size of the struct
        let size = offset;
        let alignment = self.struct_alignment(sid);
        MemLayout::new(
            Some(size),
            alignment,
            fields_info.into_boxed_slice(),
            offsets.into_boxed_slice(),
        )
    }

    fn string_layout(&self) -> MemLayout {
        MemLayout::new(None, self.target_alignment, Box::new([]), Box::new([]))
    }
}
