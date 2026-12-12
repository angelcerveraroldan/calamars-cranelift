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

pub struct TypeLowerer<'a> {
    /// front end db
    typedb: &'a ccore::global::TypeDb<'a>,
}

impl<'a> TypeLowerer<'a> {
    pub(crate) fn new(typedb: &'a ccore::global::TypeDb<'a>) -> Self {
        Self { typedb }
    }

    pub fn lower_cm_typeid(&self, cmt: ccore::ids::TypeId) -> CType {
        let t = self.typedb.get_type_unchecked(cmt);
        self.lower_cm_type(t)
    }

    // there is a good argument to be made to just make this on huge
    // function. we can fold things in later. One clear large map
    // makes for a more clear ABI
    pub fn lower_cm_type(&self, cmt: &ccore::types::Type) -> CType {
        if let Some(ctype) = Self::lower_basic_type(cmt) {
            return ctype;
        }

        todo!("only basic types are supported for now")
    }

    fn lower_basic_type(cmt: &ccore::types::Type) -> Option<CType> {
        match cmt {
            ccore::types::Type::Integer => CType::Scalar(ir::types::I64),
            ccore::types::Type::Float => CType::Scalar(ir::types::F64),
            ccore::types::Type::Boolean => CType::Scalar(ir::types::I8),
            // for now this can be a simple ascii character, later we
            // can think of utf{8,16}
            ccore::types::Type::Char => CType::Scalar(ir::types::I8),

            ccore::types::Type::Unit => CType::Erased,
            _ => return None,
        }
        .into()
    }
}
