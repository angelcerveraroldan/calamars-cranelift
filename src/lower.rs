use std::collections::HashMap;

use ccore::{Identifier, ids};
use cmir::ValueId;
use cranelift_codegen::ir::{self, MemFlagsData};
use cranelift_codegen::ir::{InstBuilder, types};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{Linkage, Module, ModuleError};

use crate::abi::CType;
use crate::layout::{LayoutArena, MemLayout, MemLayoutGenerator};

#[derive(Debug, Clone)]
pub enum FuncLoweringError {
    // generic error, used only while we get a feel of common errors
    Generic(String),
}

pub type ModuleLowerRes<A> = Result<A, FuncLoweringError>;

pub struct CraneliftModule<M: cranelift_module::Module> {
    pub functions: Vec<cranelift_module::FuncId>,
    pub layouts: Box<LayoutArena>,
    pub structure_layout_id: HashMap<ids::DStructId, ids::MemLayoutId>,

    pub module: M,
}

pub struct ModuleBuilder<'a, M: cranelift_module::Module> {
    ctx: cranelift_codegen::Context,
    module: M,
    alloca_id: cranelift_module::FuncId,
    typedb: &'a ccore::global::TypeDb<'a>,
}

impl<'a> ModuleBuilder<'a, cranelift_jit::JITModule> {
    fn define_allocator(jit_builder: &mut cranelift_jit::JITBuilder) {
        jit_builder.symbol(
            "cm_allocate_object",
            crate::runtime::cm_allocate_object as *const u8,
        );
    }

    pub fn new_jit_builder(typedb: &'a ccore::global::TypeDb<'a>) -> Result<Self, ModuleError> {
        let mut jit_builder =
            cranelift_jit::JITBuilder::new(cranelift_module::default_libcall_names())?;
        Self::define_allocator(&mut jit_builder);
        let mut jit = cranelift_jit::JITModule::new(jit_builder);
        let alloca_id = Self::declare_allocator(&mut jit);

        Ok(Self {
            ctx: jit.make_context(),
            alloca_id,
            module: jit,
            typedb,
        })
    }
}

impl<'a> ModuleBuilder<'a, cranelift_object::ObjectModule> {
    pub fn new_object_builder(typedb: &'a ccore::global::TypeDb<'a>) -> Result<Self, ModuleError> {
        // a dummy builder for now, just to show how the divide can take place between aot and jit
        let sb = cranelift_codegen::settings::builder();
        let isa_builder = cranelift_native::builder().unwrap_or_else(|msg| {
            panic!("host machine is not supported: {msg}");
        });
        let isa = isa_builder.finish(cranelift_codegen::settings::Flags::new(sb))?;
        let jit_builder = cranelift_object::ObjectBuilder::new(
            isa,
            "name",
            cranelift_module::default_libcall_names(),
        )?;
        let aot = cranelift_object::ObjectModule::new(jit_builder);
        Ok(Self {
            ctx: aot.make_context(),
            module: aot,
            typedb,
            alloca_id: todo!("AOT setup"),
        })
    }
}

impl<'a, M: cranelift_module::Module> ModuleBuilder<'a, M> {
    fn declare_allocator(module: &mut M) -> cranelift_module::FuncId {
        let mut signature = module.make_signature();
        let ptr_type = module.target_config().pointer_type();

        // MemLayoutId
        signature.params.push(ir::AbiParam::new(types::I32));
        // layout_arena: *mut LayoutArena
        signature.params.push(ir::AbiParam::new(ptr_type));
        // payload_runtime_size
        signature.params.push(ir::AbiParam::new(types::I32));
        // out_object: *mut *mut ObjectHeader
        signature.params.push(ir::AbiParam::new(ptr_type));

        // error or 0
        signature.returns.push(ir::AbiParam::new(types::I32));

        module
            .declare_function("cm_allocate_object", Linkage::Import, &signature)
            .unwrap()
    }

    fn generate_layout_arena(&self) -> (LayoutArena, HashMap<ids::DStructId, ids::MemLayoutId>) {
        // for now lets use the host alignment. Usually alignment and size are both 8, so while this
        // is not good, it probably wont cause too many issue for now.
        let target_alignment = std::mem::align_of::<*const ()>();
        let memlayoutgen = MemLayoutGenerator::new(target_alignment, self.typedb);

        // We will let the 0th index be for strings
        let mut larena = Vec::with_capacity(self.typedb.struct_defs.len() + 1);
        let mut map = HashMap::new();
        larena.push(MemLayout::string());
        for (struct_id, _) in self.typedb.struct_defs.inner().iter().enumerate() {
            let sid = ids::DStructId::from(struct_id);
            let mid = ids::MemLayoutId::from(struct_id + 1);
            map.insert(sid, mid);
            let layout = memlayoutgen.gen_struct_layout(sid);
            larena.push(layout);
        }
        (larena.into(), map)
    }

    /// convert a calamars ir signature into a cranelift signature, erasing unit types as we go
    fn lower_signature(
        &mut self,
        mir_sig: &cmir::DirectSignature,
    ) -> (ir::Signature, Box<[Option<usize>]>) {
        let mut signature = self.module.make_signature();
        let ptr_type = self.module.target_config().pointer_type();

        // handle the return type
        if let Some(abiparam) =
            crate::abi::lower_cm_typeid(&self.typedb, mir_sig.result(), ptr_type).as_abi_param()
        {
            signature.returns.push(abiparam);
        }

        // the nth input of the cranelift function may not be the nth input of the MIR function,
        // since in the MIR we do not type erase the Unit types.
        //
        // For instance: typ foo :: Unit -> Int -> Int
        // MIR: #0 is unit and #1 is int
        // Cranelift #0 is int, and there is no #1
        let mut sign_mapping = vec![];
        let mut cranelift_param_index = 0;

        for imput_param in mir_sig.params() {
            if let Some(abiparam) =
                crate::abi::lower_cm_typeid(&self.typedb, *imput_param, ptr_type).as_abi_param()
            {
                signature.params.push(abiparam);
                sign_mapping.push(Some(cranelift_param_index));
                cranelift_param_index += 1;
            } else {
                sign_mapping.push(None);
            }
        }

        (signature, sign_mapping.into())
    }

    // TODO: Mapping to take into account Unit erasure
    fn declare_function(
        &mut self,
        func_id: &cmir::FunctionId,
        func: &cmir::Function,
    ) -> ModuleLowerRes<(cranelift_module::FuncId, Box<[Option<usize>]>)> {
        let (signature, index_mapping) = self.lower_signature(&func.dsign);

        // TODO: allow us to access the actual names from the mir
        let fn_name = format!("cmf_{}", func_id.inner_id());
        self.module
            .declare_function(fn_name.as_str(), Linkage::Local, &signature)
            .map_err(|err| {
                FuncLoweringError::Generic(format!(
                    "Error generating function definition: {}",
                    err.to_string()
                ))
            })
            .map(|func_id| (func_id, index_mapping))
    }

    pub fn lower_module(mut self, calamars_module: &cmir::Module) -> CraneliftModule<M> {
        let (layout_arena, structure_layout_id) = self.generate_layout_arena();
        let box_arena = Box::new(layout_arena);

        let mut crane_func_ids = Vec::with_capacity(calamars_module.function_arena.len());
        let mut crane_func_param_map = Vec::with_capacity(calamars_module.function_arena.len());
        for (fid, func) in calamars_module.iter_functions() {
            let (id, mapping) = self.declare_function(&fid, func).unwrap();
            crane_func_ids.push(id);
            crane_func_param_map.push(mapping);
        }

        let mut builder_ctx = FunctionBuilderContext::new();
        for (calamars_func_id, func) in calamars_module.iter_functions() {
            let func_lowerer = FunctionLowerer::new(
                &mut self.ctx,
                &mut self.module,
                &self.typedb,
                func,
                &mut builder_ctx,
                &crane_func_ids,
                self.alloca_id,
                box_arena.as_ref(),
                &structure_layout_id,
                &crane_func_param_map[calamars_func_id.inner_id()],
            );
            func_lowerer.define();
            self.module
                .define_function(crane_func_ids[calamars_func_id.inner_id()], &mut self.ctx)
                .unwrap();
            self.module.clear_context(&mut self.ctx);
        }

        CraneliftModule {
            functions: crane_func_ids,
            layouts: box_arena,
            structure_layout_id,
            module: self.module,
        }
    }
}

/// builder to lower one single function from calamars ir to cranelift ir
pub struct FunctionLowerer<'a, M: cranelift_module::Module> {
    func_builder: FunctionBuilder<'a>,
    module: &'a mut M,
    typedb: &'a ccore::global::TypeDb<'a>,
    /// the function to be lowered
    func: &'a cmir::Function,
    // a mapping between the calamars and the cranelift values
    values: Vec<Option<ir::Value>>,
    function_ids: &'a Vec<cranelift_module::FuncId>,
    alloca_id: cranelift_module::FuncId,
    memlayouts: &'a LayoutArena,
    struct_layout: &'a HashMap<ids::DStructId, ids::MemLayoutId>,
    param_mapping: &'a Box<[Option<usize>]>,
}

impl<'a, M: cranelift_module::Module> FunctionLowerer<'a, M> {
    pub fn new(
        ctx: &'a mut cranelift_codegen::Context,
        module: &'a mut M,
        typedb: &'a ccore::global::TypeDb<'a>,
        func: &'a cmir::Function,
        builder_ctx: &'a mut FunctionBuilderContext,
        function_ids: &'a Vec<cranelift_module::FuncId>,
        alloca_id: cranelift_module::FuncId,
        memlayouts: &'a LayoutArena,
        struct_layout: &'a HashMap<ids::DStructId, ids::MemLayoutId>,
        param_mapping: &'a Box<[Option<usize>]>,
    ) -> Self {
        Self {
            func_builder: FunctionBuilder::new(&mut ctx.func, builder_ctx),
            module,
            typedb,
            func,
            values: Vec::new(),
            function_ids,
            alloca_id,
            memlayouts,
            struct_layout,
            param_mapping,
        }
    }

    fn init(&mut self) {
        self.values = vec![None; self.func.instructions.len()];
        self.func_builder.func.signature = self
            .module
            .declarations()
            .get_function_decl(self.function_ids[self.func.id.inner_id()])
            .signature
            .clone();
    }

    fn cmir_valueid_to_cranelift(&self, vid: &cmir::ValueId) -> ir::Value {
        let ssa_error = format!("SSA value {:?} used before being defined", *vid);
        self.values.get(vid.inner())
            .expect("This should never happen. We must ensure init creates a sufficiently long values vec")
            .expect(ssa_error.as_str())
    }

    fn cmir_valueid_to_value(&self, vid: &cmir::ValueId) -> &'a cmir::VInstruct {
        self.func.instructions.get(vid.inner_id()).unwrap()
    }

    fn map_valueids<A>(&self, values: &[cmir::ValueId], f: fn(ir::Value) -> A) -> Vec<A> {
        values
            .iter()
            .filter_map(|v| {
                // Type erasure for unit types
                let vtype = self.cmir_valueid_to_value(v).vtype;
                if self.typedb.get_type_unchecked(vtype) == &ccore::types::Type::Unit {
                    return None;
                }
                let value = self.cmir_valueid_to_cranelift(v);
                Some(f(value))
            })
            .collect()
    }

    fn insert_value(&mut self, value_id: &cmir::ValueId, value: ir::Value) {
        debug_assert!(self.values[value_id.inner_id()].is_none());
        self.values[value_id.inner_id()] = Some(value);
    }

    fn define(mut self) {
        self.init();
        let blocks = self.create_empty_blocks();

        for block_id in self.block_emmission_order() {
            let cm_block = &self.func.blocks[block_id];
            let block = blocks[block_id];

            self.add_parameters_to_block(cm_block, block, block_id);
            self.emit_block(cm_block, block, &blocks);
        }

        self.func_builder.seal_all_blocks();
        let x = self.module.target_config();
        self.func_builder.finalize(x);
    }

    // dummy function for now. this needs to be worked on, we will
    // leave it like this so that we think about using it already
    fn block_emmission_order(&self) -> Vec<usize> {
        (0..self.func.blocks.len()).collect()
    }

    fn create_empty_blocks(&mut self) -> Vec<ir::Block> {
        (0..self.func.blocks.len())
            .into_iter()
            .map(|_| self.func_builder.create_block())
            .collect()
    }

    fn add_parameters_to_block(
        &mut self,
        cm_block: &cmir::BBlock,
        block: ir::Block,
        block_id: usize,
    ) {
        // the _start block uses the signature of the function to set its params
        if block_id == 0 {
            self.func_builder
                .append_block_params_for_function_params(block);
            return;
        }

        let ptr_type = self.module.target_config().pointer_type();
        for param in &cm_block.params {
            let value = self.cmir_valueid_to_value(param);
            let vt = value.vtype;
            if let CType::Scalar(ty) = crate::abi::lower_cm_typeid(self.typedb, vt, ptr_type) {
                let cval = self.func_builder.append_block_param(block, ty);
                self.insert_value(param, cval);
            }
        }
    }

    fn emit_block(&mut self, cm_block: &cmir::BBlock, block: ir::Block, blocks: &Vec<ir::Block>) {
        self.func_builder.switch_to_block(block);
        for inst_id in &cm_block.instructs {
            let value = self.emit_valueid(inst_id);
            if let Some(value) = value {
                self.insert_value(inst_id, value);
            }
        }
        self.emit_terminator(&cm_block.finally, blocks);
    }

    fn emit_valueid(&mut self, inst_id: &cmir::ValueId) -> Option<cranelift_codegen::ir::Value> {
        let inst = self.cmir_valueid_to_value(inst_id);
        match &inst.kind {
            cmir::VInstructionKind::Constant(consts) => self.emit_const(consts),
            cmir::VInstructionKind::ConstDataPointer { data } => todo!(),
            cmir::VInstructionKind::Binary { op, lhs, rhs } => {
                self.emit_binary(op, lhs, rhs).into()
            }
            cmir::VInstructionKind::BitwiseBinary { op, lhs, rhs } => todo!(),
            cmir::VInstructionKind::Unary { op, on } => self.emit_unary(op, on).into(),
            // Some of the args may return Unit, and thus have no ssa value
            cmir::VInstructionKind::Call { callee, args } => {
                let args = self.map_valueids(args, |x| x);
                let fref = match callee {
                    cmir::Callee::Function(function_id) => {
                        let fid = self.function_ids[function_id.inner_id()];
                        self.module
                            .declare_func_in_func(fid, self.func_builder.func)
                    }
                    cmir::Callee::Extern(_) => {
                        todo!("handle native functions and ffis")
                    }
                };
                let fncallinst = self.func_builder.ins().call(fref, &args);
                // for now this works since we always only return
                // one or none, later this can be modified as we
                // did in the term
                self.func_builder.inst_results(fncallinst).first().copied()
            }
            cmir::VInstructionKind::StructInit { ds_id, fields } => {
                self.emit_struct_init(ds_id, fields)
            }
            cmir::VInstructionKind::ExtractField {
                source,
                ds_id,
                index,
            } => self.emit_struct_load(source, ds_id, *index, inst.vtype),
            cmir::VInstructionKind::Parameter { index } => {
                if self.typedb.get_type_unchecked(inst.vtype) == &ccore::types::Type::Unit {
                    None
                } else {
                    // we can guarantee that this is not none, since its not unit
                    let index = self.param_mapping[*index as usize].unwrap();
                    self.func_builder
                        .block_params(self.func_builder.current_block().unwrap())[index]
                        .into()
                }
            }
        }
    }

    fn emit_struct_init(
        &mut self,
        ds_id: &ids::DStructId,
        fields: &Box<[ValueId]>,
    ) -> Option<ir::Value> {
        let ptr_type = self.module.target_config().pointer_type();

        let allocator_ref = self
            .module
            .declare_func_in_func(self.alloca_id, self.func_builder.func);

        let memlay_id = self.struct_layout.get(&ds_id).unwrap().inner_id();
        let memlay_id_value = self
            .func_builder
            .ins()
            .iconst(ir::types::I32, memlay_id as i64);

        let arena_ptr = std::ptr::from_ref(self.memlayouts);
        let arena_arg = self
            .func_builder
            .ins()
            .iconst(ptr_type, arena_ptr.expose_provenance() as i64);

        // structs always have compile time known size
        let runtime_size = self.func_builder.ins().iconst(ir::types::I32, -1);

        let pointer_bytes = u32::from(self.module.target_config().pointer_bytes());
        let align_shift = std::mem::align_of::<*mut ()>().trailing_zeros() as u8;
        let out_slot: ir::StackSlot =
            self.func_builder
                .create_sized_stack_slot(ir::StackSlotData::new(
                    ir::StackSlotKind::ExplicitSlot,
                    pointer_bytes,
                    align_shift,
                ));
        let out_slot_addr = self.func_builder.ins().stack_addr(ptr_type, out_slot, 0);
        let args = [memlay_id_value, arena_arg, runtime_size, out_slot_addr];
        let fncallinst = self.func_builder.ins().call(allocator_ref, &args);
        let malloc_ret = self.func_builder.inst_results(fncallinst)[0];
        // if the return was not ok, then lets just trap
        self.func_builder
            .ins()
            .trapnz(malloc_ret, ir::TrapCode::unwrap_user(1));

        // now we need to fill the data of the struct
        let objptr = self
            .func_builder
            .ins()
            // We want to read a ptr, so the mem type is also ptr_type
            .stack_load(ptr_type, ptr_type, out_slot, 0);

        let struct_info = self.struct_layout.get(ds_id).unwrap();
        let struct_layout: &MemLayout = self.memlayouts.get(struct_info.inner_id()).unwrap();
        let (_, payload_offset) =
            crate::runtime::_payload_offset(*struct_info, self.memlayouts, None).unwrap();
        for (id, field) in fields.iter().enumerate() {
            let vtype = self.cmir_valueid_to_value(field).vtype;
            if self.typedb.get_type_unchecked(vtype) == &ccore::types::Type::Unit {
                // unit types do not have an ssa value
                continue;
            }
            let value = self.cmir_valueid_to_cranelift(field);
            let field_offset = struct_layout.offsets[id];
            let field_offset =
                ir::immediates::Offset32::new((payload_offset + field_offset) as i32);
            self.func_builder
                .ins()
                .store(MemFlagsData::new(), value, objptr, field_offset);
        }

        Some(objptr)
    }

    fn emit_struct_load(
        &mut self,
        source: &ValueId,
        ds_id: &ids::DStructId,
        index: usize,
        vtype: ids::TypeId,
    ) -> Option<ir::Value> {
        let ptr_type = self.module.target_config().pointer_type();
        let ty = match crate::abi::lower_cm_typeid(self.typedb, vtype, ptr_type) {
            CType::Scalar(ty) => ty,
            // unit types do not have an ssa value
            CType::Erased => return None,
        };
        // find where we have stored the struct (ptr)
        let value = self.cmir_valueid_to_cranelift(source);
        let struct_info = self.struct_layout.get(ds_id).unwrap();
        let (_, payload_offset) =
            crate::runtime::_payload_offset(*struct_info, self.memlayouts, None).unwrap();
        let struct_layout: &MemLayout = self.memlayouts.get(struct_info.inner_id()).unwrap();
        let field_offset = struct_layout.offsets[index];
        let total_offset = ir::immediates::Offset32::new((payload_offset + field_offset) as i32);
        let loaded_field =
            self.func_builder
                .ins()
                .load(ty, MemFlagsData::new(), value, total_offset);
        Some(loaded_field)
    }

    fn emit_const(&mut self, consts: &cmir::Consts) -> Option<ir::Value> {
        match consts {
            cmir::Consts::Unit => None, // erase
            cmir::Consts::I64(i) => self.func_builder.ins().iconst(types::I64, *i).into(),
            cmir::Consts::Bool(b) => Some(
                self.func_builder
                    .ins()
                    .iconst(types::I8, if *b { 1 } else { 0 }),
            ),
            cmir::Consts::String(_) => todo!("strings are not supported"),
        }
    }

    #[rustfmt::skip]
    fn emit_binary(&mut self, op: &cmir::BinaryOperator, lhs: &ValueId, rhs: &ValueId) -> ir::Value {
        let lhst = self.cmir_valueid_to_value(&lhs).vtype;
        let rhst = self.cmir_valueid_to_value(&rhs).vtype;
        if lhst != rhst {
            panic!("type mixing is not supported yet")
        }

        let lhs = self.cmir_valueid_to_cranelift(&lhs);
        let rhs = self.cmir_valueid_to_cranelift(&rhs);
        match op {
            cmir::BinaryOperator::Add      => self.func_builder.ins().iadd(lhs, rhs),
            cmir::BinaryOperator::Sub      => self.func_builder.ins().isub(lhs, rhs),
            cmir::BinaryOperator::Times    => self.func_builder.ins().imul(lhs, rhs),
            cmir::BinaryOperator::Div      => self.func_builder.ins().sdiv(lhs, rhs),
            cmir::BinaryOperator::Modulo   => self.func_builder.ins().srem(lhs, rhs),
            cmir::BinaryOperator::EqEq     => self.func_builder.ins().icmp(ir::condcodes::IntCC::Equal, lhs, rhs),
            cmir::BinaryOperator::NotEqual => self.func_builder.ins().icmp(ir::condcodes::IntCC::NotEqual, lhs, rhs),
            cmir::BinaryOperator::Greater  => self.func_builder.ins().icmp(ir::condcodes::IntCC::SignedGreaterThan, lhs, rhs),
            cmir::BinaryOperator::Geq      => self.func_builder.ins().icmp(ir::condcodes::IntCC::SignedGreaterThanOrEqual, lhs, rhs),
            cmir::BinaryOperator::Lesser   => self.func_builder.ins().icmp(ir::condcodes::IntCC::SignedLessThan, lhs, rhs),
            cmir::BinaryOperator::Leq      => self.func_builder.ins().icmp(ir::condcodes::IntCC::SignedLessThanOrEqual, lhs, rhs),
            cmir::BinaryOperator::And      => self.func_builder.ins().band(lhs, rhs),
            cmir::BinaryOperator::Or       => self.func_builder.ins().bor(lhs, rhs),
            cmir::BinaryOperator::Xor      => self.func_builder.ins().bxor(lhs, rhs),
        }
    }

    fn emit_unary(&mut self, op: &cmir::UnaryOperator, val: &ValueId) -> ir::Value {
        let val = self.cmir_valueid_to_cranelift(&val);
        match op {
            cmir::UnaryOperator::Not => {
                let temp_const = self.func_builder.ins().iconst(types::I8, 1); // tmp true bool
                self.func_builder
                    .ins()
                    .icmp(ir::condcodes::IntCC::NotEqual, val, temp_const)
            }
            cmir::UnaryOperator::Negate => self.func_builder.ins().ineg(val),
        }
    }

    fn emit_terminator(&mut self, term: &Option<cmir::Terminator>, blocks: &Vec<ir::Block>) {
        let Some(term) = term else { return };
        match term {
            cmir::Terminator::Return(Some(value_id)) => {
                // Type erase the reuturn type if its a unit type
                let vtype = self.cmir_valueid_to_value(value_id).vtype;
                if self.typedb.get_type_unchecked(vtype) == &ccore::types::Type::Unit {
                    self.func_builder.ins().return_(&[]);
                } else {
                    let value = self.cmir_valueid_to_cranelift(value_id);
                    self.func_builder.ins().return_(&[value]);
                }
            }
            cmir::Terminator::Return(None) => {
                self.func_builder.ins().return_(&[]);
            }
            // TODO: This is not ideal, we should be using a return
            // call instruction instead of making the function call
            // and then returning. Right now that gives issues because
            // SystemV ISA will not work with the tail recursive
            // functions, we need to use Tail on functions that are
            // either tall recursive or that call tail recursive
            // functions iiuc
            cmir::Terminator::Call { callee, args } => {
                let args = self.map_valueids(args, |x| x);
                let fref = match callee {
                    cmir::Callee::Function(function_id) => {
                        let fid = self.function_ids[function_id.inner_id()];
                        self.module
                            .declare_func_in_func(fid, self.func_builder.func)
                    }
                    cmir::Callee::Extern(_) => {
                        todo!("handle native functions and ffis")
                    }
                };
                let fncallinst = self.func_builder.ins().call(fref, &args);
                let rets = self.func_builder.inst_results(fncallinst).to_vec();
                self.func_builder.ins().return_(&rets);
            }
            cmir::Terminator::Br { jump } => {
                let block_args = self.map_valueids(jump.args(), ir::BlockArg::Value);
                let target_block = blocks[jump.target().inner_id()];
                self.func_builder.ins().jump(target_block, &block_args);
            }
            cmir::Terminator::BrIf {
                condition,
                then_jump,
                else_jump,
            } => {
                let then_args = self.map_valueids(then_jump.args(), ir::BlockArg::Value);
                let then_target = blocks[then_jump.target().inner_id()];
                let else_args = self.map_valueids(else_jump.args(), ir::BlockArg::Value);
                let else_target = blocks[else_jump.target().inner_id()];
                let cond = self.cmir_valueid_to_cranelift(condition);
                self.func_builder.ins().brif(
                    cond,
                    then_target,
                    &then_args,
                    else_target,
                    &else_args,
                );
            }
        }
    }
}
