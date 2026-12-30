use std::any::{Any, TypeId};
use std::mem::transmute;

use cranelift::codegen::ir::BlockArg;
use cranelift::jit::{JITBuilder, JITModule};
use cranelift::module::{DataDescription, FuncId, Linkage, Module};
pub use cranelift::object::object;
use cranelift::object::{ObjectBuilder, ObjectModule};
use cranelift::prelude::*;
use object::write::Object;

use crate::chunk_list::ChunkList;
use crate::consts;
use crate::ir::IR::{self, *};

pub fn jit(ir: ChunkList<IR>) -> anyhow::Result<()> {
    // set up cranelift module & context
    let mut flag_builder = settings::builder();
    flag_builder.set("use_colocated_libcalls", "false")?;
    flag_builder.set("is_pic", "false")?;
    flag_builder.set("opt_level", "speed")?;
    let isa_builder = cranelift::native::builder()
        .map_err(|msg| anyhow::format_err!("host machine is not supported: {msg}"))?;
    let isa = isa_builder
        .finish(settings::Flags::new(flag_builder))
        .unwrap();
    let builder = JITBuilder::with_isa(isa, cranelift::module::default_libcall_names());
    let mut module = JITModule::new(builder);

    let id = go(ir, &mut module)?;
    module.finalize_definitions()?;

    let entry_ptr = module.get_finalized_function(id);
    let entry = unsafe { transmute::<*const u8, fn() -> ()>(entry_ptr) };

    entry();

    Ok(())
}

pub fn aot(ir: ChunkList<IR>) -> anyhow::Result<Object<'static>> {
    // set up cranelift module & context
    let mut flag_builder = settings::builder();
    flag_builder.set("is_pic", "true")?;
    flag_builder.set("opt_level", "speed")?;
    let isa_builder = cranelift::native::builder()
        .map_err(|msg| anyhow::format_err!("host machine is not supported: {msg}"))?;
    let isa = isa_builder
        .finish(settings::Flags::new(flag_builder))
        .unwrap();
    let builder = ObjectBuilder::new(isa, "boyfriend", cranelift::module::default_libcall_names())?;
    let mut module = ObjectModule::new(builder);

    go(ir, &mut module)?;

    let object = module.finish();

    Ok(object.object)
}

fn go<M: Any + Module>(ir: ChunkList<IR>, module: &mut M) -> anyhow::Result<FuncId> {
    let mut ctx = module.make_context();

    let size_t = module.target_config().pointer_type();

    // initialize entry point
    let mut builder_context = FunctionBuilderContext::new();
    let mut builder = FunctionBuilder::new(&mut ctx.func, &mut builder_context);
    let entry_block = builder.create_block();
    builder.switch_to_block(entry_block);
    builder.seal_block(entry_block);
    let tape_ptr = Variable::from_u32(0);
    builder.declare_var(size_t);
    let zero = builder.ins().iconst(size_t, 0);
    builder.def_var(tape_ptr, zero);

    // initialize tape
    let tape_id = {
        let mut data_description = DataDescription::new();
        data_description.define_zeroinit(consts::TAPE_SIZE);
        let tape_data_id = module.declare_data("tape", Linkage::Export, true, false)?;
        module.define_data(tape_data_id, &data_description)?;
        if let Some(jit_module) = (module as &mut dyn Any).downcast_mut::<JITModule>() {
            jit_module.finalize_definitions()?;
        }

        module.declare_data_in_func(tape_data_id, builder.func)
    };

    // initialize dlsym functions with *macro magic*
    macro_rules! dlsym {
        ($(fn $name:ident($($arg:ident),*) $(-> $ret:ident)?;)+) => {
            $(dlsym!(fn $name($($arg),*) $(-> $ret)?);)+
        };

        (fn $name:ident($($arg:ident),*) $(-> $ret:ident)?) => {
            let $name = {
                use types::*;

                let mut sig = module.make_signature();
                $(sig.params.push(AbiParam::new($arg));)*
                $(sig.returns.push(AbiParam::new($ret));)?
                let local_ref = module.declare_function(stringify!($name), Linkage::Import, &sig)?;
                module.declare_func_in_func(local_ref, builder.func)
            };
        };
    }

    dlsym! {
        fn getchar() -> I8;
        fn putchar(I8) -> I32;
        fn fflush(size_t) -> I32;
        fn memchr(size_t, I8, size_t) -> size_t;
        fn memrchr(size_t, I8, size_t) -> size_t;
        fn syscall(I32, size_t, size_t, size_t, size_t, size_t, size_t) -> I32;
    }

    let mut loops = Vec::new();

    let tape_mem_flags = MemFlagsData::trusted().with_can_move(true);

    for inst in ir {
        match inst {
            Shift { amount } => {
                let tape_ptr_value = builder.use_var(tape_ptr);
                let added = builder.ins().iadd_imm_s(tape_ptr_value, amount as i64);
                let anded = builder.ins().band_imm_s(added, 0xFFFF);
                builder.def_var(tape_ptr, anded);
            }
            Arithmetic { amount } => {
                let tape_start = builder.ins().symbol_value(size_t, tape_id);

                let tape_ptr_value = builder.use_var(tape_ptr);
                let (addr, _overflow) = builder.ins().uadd_overflow(tape_start, tape_ptr_value);
                let current_value = builder.ins().load(types::I8, tape_mem_flags, addr, 0);
                let new_value = builder.ins().iadd_imm_s(current_value, amount as i64);
                builder.ins().store(tape_mem_flags, new_value, addr, 0);
            }
            LoopStart { .. } => {
                let start_block = builder.create_block();
                let body_block = builder.create_block();
                let after_block = builder.create_block();

                builder.ins().jump(start_block, &[]);
                builder.switch_to_block(start_block);
                let tape_ptr_value = builder.use_var(tape_ptr);
                let tape_start = builder.ins().symbol_value(size_t, tape_id);
                let (addr, _overflow) = builder.ins().uadd_overflow(tape_start, tape_ptr_value);
                let current_value = builder.ins().load(types::I8, tape_mem_flags, addr, 0);
                builder
                    .ins()
                    .brif(current_value, body_block, &[], after_block, &[]);

                builder.switch_to_block(body_block);
                builder.seal_block(body_block);

                loops.push((start_block, after_block));
            }
            LoopEnd { .. } => {
                let Some((start_block, after_block)) = loops.pop() else {
                    unreachable!()
                };
                builder.ins().jump(start_block, &[]);
                builder.seal_block(start_block);

                builder.switch_to_block(after_block);
                builder.seal_block(after_block);
            }
            Input => {
                let tape_ptr_value = builder.use_var(tape_ptr);
                let tape_start = builder.ins().symbol_value(size_t, tape_id);
                let (addr, _overflow) = builder.ins().uadd_overflow(tape_start, tape_ptr_value);
                let call = builder.ins().call(getchar, &[]);
                let call_result = builder.inst_results(call)[0];

                builder.ins().store(tape_mem_flags, call_result, addr, 0);
            }
            Output => {
                let tape_ptr_value = builder.use_var(tape_ptr);
                let tape_start = builder.ins().symbol_value(size_t, tape_id);
                let (addr, _overflow) = builder.ins().uadd_overflow(tape_start, tape_ptr_value);
                let current_value = builder.ins().load(types::I8, tape_mem_flags, addr, 0);
                builder.ins().call(putchar, &[current_value]);
            }
            Zero => {
                let tape_ptr_value = builder.use_var(tape_ptr);
                let tape_start = builder.ins().symbol_value(size_t, tape_id);
                let (addr, _overflow) = builder.ins().uadd_overflow(tape_start, tape_ptr_value);
                let zero = builder.ins().iconst(types::I8, 0);

                builder.ins().store(tape_mem_flags, zero, addr, 0);
            }
            Multiply {
                amount,
                output_offset,
            } => {
                let tape_ptr_value = builder.use_var(tape_ptr);
                let tape_start = builder.ins().symbol_value(size_t, tape_id);
                let (addr, _overflow) = builder.ins().uadd_overflow(tape_start, tape_ptr_value);
                let current_value = builder.ins().load(types::I8, tape_mem_flags, addr, 0);
                let zero = builder.ins().iconst(types::I8, 0);
                builder.ins().store(tape_mem_flags, zero, addr, 0);

                let amount_value = builder.ins().iconst(types::I8, amount as i64);
                let (mul_result, _overflow) =
                    builder.ins().umul_overflow(current_value, amount_value);

                let output_addr = builder.ins().iadd_imm_s(addr, output_offset as i64);
                let output_current_value =
                    builder
                        .ins()
                        .load(types::I8, tape_mem_flags, output_addr, 0);
                let (new_value, _overflow) = builder
                    .ins()
                    .uadd_overflow(output_current_value, mul_result);

                builder
                    .ins()
                    .store(tape_mem_flags, new_value, output_addr, 0);
            }
            Move { output_offset } => {
                let tape_ptr_value = builder.use_var(tape_ptr);
                let tape_start = builder.ins().symbol_value(size_t, tape_id);
                let (addr, _overflow) = builder.ins().uadd_overflow(tape_start, tape_ptr_value);
                let current_value = builder.ins().load(types::I8, tape_mem_flags, addr, 0);
                let zero = builder.ins().iconst(types::I8, 0);
                builder.ins().store(tape_mem_flags, zero, addr, 0);

                let output_addr = builder.ins().iadd_imm_s(addr, output_offset as i64);
                let output_current_value =
                    builder
                        .ins()
                        .load(types::I8, tape_mem_flags, output_addr, 0);
                let (new_value, _overflow) = builder
                    .ins()
                    .uadd_overflow(output_current_value, current_value);

                builder
                    .ins()
                    .store(tape_mem_flags, new_value, output_addr, 0);
            }
            anchor_direction @ (AnchorRight | AnchorLeft) => {
                let search_block = builder.create_block();
                let reverse_search_block = builder.create_block();
                let bail_block = builder.create_block();
                let success_block = builder.create_block();

                builder.append_block_param(success_block, types::I64);

                let tape_ptr_value = builder.use_var(tape_ptr);
                let tape_start = builder.ins().symbol_value(size_t, tape_id);
                let (addr, _overflow) = builder.ins().uadd_overflow(tape_start, tape_ptr_value);
                let current_value = builder.ins().load(types::I8, tape_mem_flags, addr, 0);

                let decremented = builder.ins().iadd_imm_s(current_value, -1);
                builder.ins().store(tape_mem_flags, decremented, addr, 0);

                builder.ins().brif(
                    current_value,
                    search_block,
                    &[],
                    success_block,
                    &[BlockArg::Value(addr)],
                );

                builder.switch_to_block(search_block);
                builder.seal_block(search_block);

                let anchor_value = builder.ins().iconst(types::I8, 0xFF);

                let dist_to_start = tape_ptr_value;
                let dist_to_end = {
                    let tape_size = builder.ins().iconst(types::I64, consts::TAPE_SIZE as i64);
                    builder.ins().isub(tape_size, tape_ptr_value)
                };

                let first_call = builder.ins().call(
                    if anchor_direction == AnchorRight {
                        memchr
                    } else {
                        memrchr
                    },
                    &[
                        if anchor_direction == AnchorRight {
                            addr
                        } else {
                            tape_start
                        },
                        anchor_value,
                        if anchor_direction == AnchorRight {
                            dist_to_end
                        } else {
                            dist_to_start
                        },
                    ],
                );
                let first_call_result = builder.inst_results(first_call)[0];

                builder.ins().brif(
                    first_call_result,
                    success_block,
                    &[BlockArg::Value(first_call_result)],
                    reverse_search_block,
                    &[],
                );

                builder.set_cold_block(reverse_search_block);
                builder.switch_to_block(reverse_search_block);
                builder.seal_block(reverse_search_block);

                let second_call = builder.ins().call(
                    if anchor_direction == AnchorRight {
                        memrchr
                    } else {
                        memchr
                    },
                    &[
                        if anchor_direction == AnchorRight {
                            tape_start
                        } else {
                            addr
                        },
                        anchor_value,
                        if anchor_direction == AnchorRight {
                            dist_to_start
                        } else {
                            dist_to_end
                        },
                    ],
                );
                let second_call_result = builder.inst_results(second_call)[0];

                builder.ins().brif(
                    second_call_result,
                    success_block,
                    &[BlockArg::Value(second_call_result)],
                    bail_block,
                    &[],
                );

                builder.set_cold_block(bail_block);
                builder.switch_to_block(bail_block);
                builder.seal_block(bail_block);

                // TODO: print an error message and exit
                builder.ins().trap(TrapCode::STACK_OVERFLOW);

                builder.switch_to_block(success_block);
                builder.seal_block(success_block);

                let found_ptr = builder.block_params(success_block)[0];
                let index = builder.ins().isub(found_ptr, tape_start);
                builder.def_var(tape_ptr, index);

                let zero = builder.ins().iconst(types::I8, 0);
                builder.ins().store(tape_mem_flags, zero, found_ptr, 0);
            }
        }
    }

    if (module as &dyn Any).type_id() == TypeId::of::<ObjectModule>() {
        let zero = builder.ins().iconst(types::I64, 0);

        let null = zero;
        builder.ins().call(fflush, &[null]);

        let sys_exit = builder.ins().iconst(types::I32, 60);
        let exit_code = zero;
        let pad = zero;
        builder
            .ins()
            .call(syscall, &[sys_exit, exit_code, pad, pad, pad, pad, pad]);
    }

    builder.ins().return_(&[]);

    builder.finalize(module.target_config());

    let id = module.declare_function("main", Linkage::Export, &ctx.func.signature)?;
    module.define_function(id, &mut ctx)?;
    module.clear_context(&mut ctx);

    Ok(id)
}
