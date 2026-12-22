// References:
// - https://github.com/bytecodealliance/wasmtime/blob/55577231da9fd3af128b3def10de515a8bdf9645/cranelift/jit/tests/basic.rs#L156-L206
// - https://github.com/bytecodealliance/wasmtime/blob/af889753ac9218cb98eb0ed3ffd5e26ee8650c3e/crates/cranelift/src/func_environ/gc/null.rs#L238-L283

pub mod abi;
pub mod lower;
pub mod layout;
pub mod runtime;

pub(crate) mod utils;
