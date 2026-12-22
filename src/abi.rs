use ccore;
use cranelift_codegen::ir::{self, AbiParam};

pub enum CType {
    Scalar(ir::types::Type),
    /// Unit types in calamars should be removed when lowering. They
    /// are purely semantic.
    Erased,
}

impl CType {
    pub fn as_abi_param(&self) -> Option<AbiParam> {
        match self {
            CType::Scalar(ty) => Some(AbiParam::new(*ty)),
            CType::Erased => None,
        }
    }
}

pub fn lower_cm_typeid(typedb: &ccore::global::TypeDb<'_>, cmt: ccore::ids::TypeId,  target_ptr_type: ir::types::Type) -> CType {
    let t = typedb.get_type_unchecked(cmt);
    lower_cm_type(t, target_ptr_type)
}

pub fn lower_cm_type(cmt: &ccore::types::Type, target_ptr_type: ir::types::Type) -> CType {
    match cmt {
        ccore::types::Type::Error => unreachable!("error types shuold not reach MIR / CLIF"),

        ccore::types::Type::Integer => CType::Scalar(ir::types::I64),
        ccore::types::Type::Float => CType::Scalar(ir::types::F64),
        ccore::types::Type::Boolean => CType::Scalar(ir::types::I8),
        // for now this can be a simple ascii character, later we
        // can think of utf{8,16}
        ccore::types::Type::Char => CType::Scalar(ir::types::I8),
        ccore::types::Type::Unit => CType::Erased,
        ccore::types::Type::String => todo!(),
        ccore::types::Type::Array(_) => todo!("arrays not yet impl"),
        ccore::types::Type::Function { .. } => todo!("functions note yet impl"),
        ccore::types::Type::Structure(_) => CType::Scalar(target_ptr_type),
    }
}
