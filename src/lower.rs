use ccore::Identifier;
use cmir::{BitwiseBinaryOperator, ValueId};
use cranelift_codegen::ir;
use cranelift_codegen::ir::{InstBuilder, Signature, types};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{Linkage, Module, ModuleError};

use crate::abi::{CType, TypeLowerer};

#[derive(Debug, Clone)]
pub enum FuncLoweringError {
    // generic error, used only while we get a feel of common errors
    Generic(String),
}

pub type ModuleLowerRes<A> = Result<A, FuncLoweringError>;

pub struct ModuleBuilder<'a, M: cranelift_module::Module> {
    ctx: cranelift_codegen::Context,
    module: M,

    tl: &'a crate::abi::TypeLowerer<'a>,
}

impl<'a> ModuleBuilder<'a, cranelift_jit::JITModule> {
    pub fn new_jit_builder(tl: &'a crate::abi::TypeLowerer) -> Result<Self, ModuleError> {
        let jit_builder =
            cranelift_jit::JITBuilder::new(cranelift_module::default_libcall_names())?;
        let jit = cranelift_jit::JITModule::new(jit_builder);

        Ok(Self {
            ctx: jit.make_context(),
            module: jit,
            tl,
        })
    }
}

impl<'a> ModuleBuilder<'a, cranelift_object::ObjectModule> {
    pub fn new_object_builder(tl: &'a crate::abi::TypeLowerer) -> Result<Self, ModuleError> {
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
            tl,
        })
    }
}

impl<'a, M: cranelift_module::Module> ModuleBuilder<'a, M> {
    /// convert a calamars ir signature into a cranelift signature, erasing unit types as we go
    fn lower_signature(&mut self, mir_sig: &cmir::DirectSignature) -> Signature {
        let mut signature = self.module.make_signature();

        // handle the return type
        if let Some(abiparam) = self.tl.lower_cm_typeid(mir_sig.result()).as_abi_param() {
            signature.returns.push(abiparam);
        }
        // handle the input types
        for imput_param in mir_sig.params() {
            if let Some(abiparam) = self.tl.lower_cm_typeid(*imput_param).as_abi_param() {
                signature.params.push(abiparam);
            }
        }

        signature
    }

    fn declare_function(
        &mut self,
        func_id: &cmir::FunctionId,
        func: &cmir::Function,
    ) -> ModuleLowerRes<cranelift_module::FuncId> {
        let signature = self.lower_signature(&func.dsign);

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
    }

    pub fn lower_module(
        &mut self,
        calamars_module: &cmir::Module,
    ) -> Vec<cranelift_module::FuncId> {
        let mut crane_func_ids = Vec::with_capacity(calamars_module.function_arena.len());
        for (fid, func) in calamars_module.iter_functions() {
            let id = self.declare_function(&fid, func).unwrap();
            crane_func_ids.push(id);
        }

        let mut builder_ctx = FunctionBuilderContext::new();
        for (calamars_func_id, func) in calamars_module.iter_functions() {
            let func_lowerer = FunctionLowerer::new(
                &mut self.ctx,
                &mut self.module,
                &self.tl,
                func,
                &mut builder_ctx,
                &crane_func_ids,
            );
            func_lowerer.define();
            self.module
                .define_function(crane_func_ids[calamars_func_id.inner_id()], &mut self.ctx)
                .unwrap();
            self.module.clear_context(&mut self.ctx);
        }
        crane_func_ids
    }

    pub fn into_module(self) -> M {
        self.module
    }
}

/// builder to lower one single function from calamars ir to cranelift ir
pub struct FunctionLowerer<'a, M: cranelift_module::Module> {
    func_builder: FunctionBuilder<'a>,
    module: &'a mut M,
    tl: &'a crate::abi::TypeLowerer<'a>,
    /// the function to be lowered
    func: &'a cmir::Function,
    // a mapping between the calamars and the cranelift values
    values: Vec<Option<ir::Value>>,
    function_ids: &'a Vec<cranelift_module::FuncId>,
}

impl<'a, M: cranelift_module::Module> FunctionLowerer<'a, M> {
    pub fn new(
        ctx: &'a mut cranelift_codegen::Context,
        module: &'a mut M,
        tl: &'a crate::abi::TypeLowerer<'a>,
        func: &'a cmir::Function,
        builder_ctx: &'a mut FunctionBuilderContext,
        function_ids: &'a Vec<cranelift_module::FuncId>,
    ) -> Self {
        Self {
            func_builder: FunctionBuilder::new(&mut ctx.func, builder_ctx),
            module,
            tl,
            func,
            values: Vec::new(),
            function_ids,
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
            .map(|v| {
                let value = self.cmir_valueid_to_cranelift(v);
                f(value)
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

        for param in &cm_block.params {
            let value = self.cmir_valueid_to_value(param);
            let vt = value.vtype;
            if let CType::Scalar(ty) = self.tl.lower_cm_typeid(vt) {
                let cval = self.func_builder.append_block_param(block, ty);
                self.insert_value(param, cval);
            }
        }
    }

    fn emit_block(&mut self, cm_block: &cmir::BBlock, block: ir::Block, blocks: &Vec<ir::Block>) {
        self.func_builder.switch_to_block(block);

        for inst_id in &cm_block.instructs {
            let inst = self.cmir_valueid_to_value(inst_id);
            let value = match &inst.kind {
                cmir::VInstructionKind::Constant(consts) => self.emit_const(consts),
                cmir::VInstructionKind::ConstDataPointer { data } => todo!(),
                cmir::VInstructionKind::Binary { op, lhs, rhs } => {
                    self.emit_binary(op, lhs, rhs).into()
                }
                cmir::VInstructionKind::BitwiseBinary { op, lhs, rhs } => todo!(),
                cmir::VInstructionKind::Unary { op, on } => self.emit_unary(op, on).into(),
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
                cmir::VInstructionKind::StructInit { ds_id, fields } => todo!(),
                cmir::VInstructionKind::ExtractField {
                    source,
                    ds_id,
                    index,
                } => todo!(),
                cmir::VInstructionKind::Parameter { index } => {
                    self.func_builder.block_params(block)[*index as usize].into()
                }
            };

            if let Some(value) = value {
                self.insert_value(inst_id, value);
            }
        }

        self.emit_terminator(&cm_block.finally, blocks);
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
                let value = self.cmir_valueid_to_cranelift(value_id);
                self.func_builder.ins().return_(&[value]);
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
