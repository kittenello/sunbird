//! Desktop Phoenix's DM call idle disconnect (`ops/calls.rs`) and guild AFK
//! voice timers (`ops-voice/src/guild_afk_timeout.rs`), which
//! `phoenix.ui.disableCallIdle` suppresses.
//!
//! - `dm_idle`: the solo-in-DM-call check called by every `CallIdleManager`
//!   entry point and by the 3-minute `call_idle_disconnect` timer callback.
//!   Returning `None` keeps the timer from starting and aborts an active one.
//! - `afk_move`: the `guild_afk_timeout` callback that logs `"afk move"` and
//!   moves the user into the guild's AFK channel.
//! - `afk_disconnect`: the `guild_afk_timeout` callback that logs
//!   `"afk disconnect"` and disconnects the user after extended AFK time.

use std::collections::HashSet;

use phoenix_hook::image::Image;

use crate::{
   Found,
   index::{
      Func,
      Funcs,
      Index,
      Isa,
   },
   one,
};

const MAX_FUTURE_SIZE: usize = 0x1_0000;
const MAX_FUTURE_ALIGN: usize = 64;
/// Upper bound on an out-of-line `Box::pin::<F>` boxing helper (matching
/// `http::find_poll_vtable`).
const MAX_BOXER_SIZE: usize = 0x80;

/// Native guild AFK timeout hooks in Desktop Phoenix.
#[derive(Clone, Copy, Debug)]
pub struct GuildAfk {
   /// `guild_afk_timeout` AFK channel move callback.
   pub move_cb:    usize,
   /// `guild_afk_timeout` AFK disconnect callback.
   pub disconnect: usize,
}

/// Native voice idle hooks in Desktop Phoenix.
#[derive(Clone, Copy, Debug)]
pub struct CallIdle {
   /// `is_alone_in_dm_call` check returning `Option<ChannelId>`.
   pub dm_idle:        usize,
   /// `guild_afk_timeout` AFK channel move callback.
   pub afk_move:       usize,
   /// `guild_afk_timeout` AFK disconnect callback.
   pub afk_disconnect: usize,
}

fn require_x86_64(ix: &Index<'_>) -> Found<()> {
   if !matches!(ix.isa, Isa::X86_64 { .. }) {
      return Err("call idle hooks are x86-64 only".to_owned());
   }
   Ok(())
}

/// Locates the DM call idle check and both guild AFK voice timeout callbacks.
pub fn call_idle(ix: &Index<'_>) -> Found<CallIdle> {
   let dm = dm_idle(ix)?;
   let afk = guild_afk(ix)?;
   if dm == afk.move_cb || dm == afk.disconnect {
      return Err(format!(
         "DM call idle check {dm:#x} collides with guild AFK callbacks ({:#x}, {:#x})",
         afk.move_cb, afk.disconnect
      ));
   }
   Ok(CallIdle {
      dm_idle:        dm,
      afk_move:       afk.move_cb,
      afk_disconnect: afk.disconnect,
   })
}

/// Locates the solo-in-DM-call check (`is_alone_in_dm_call`) without relying on
/// temporary experiment literals.
///
/// The 3-minute timer callback (`call_idle_disconnect`) is a `Future::poll`
/// spawned by `CallIdleManager::start` (which loads its 4-word `dyn Future`
/// vtable `[drop_in_place, size, align, poll]`). Every entry point that arms
/// the timer calls `CallIdleManager::start` right after checking `dm_idle`, and
/// `call_idle_disconnect` re-checks `dm_idle` when the timer fires.
///
/// `dm_idle` is therefore the unique flag-returning callee of
/// `call_idle_disconnect` (excluding `call_idle_disconnect` and the spawners
/// themselves) with at least two callers whose callers all lie inside
/// `{call_idle_disconnect}` union the callers of `CallIdleManager::start`, with
/// clean fallbacks when `CallIdleManager::start` is fully or partially inlined
/// into its callers or when `Box::pin::<F>` stays out of line.
pub fn dm_idle(ix: &Index<'_>) -> Found<usize> {
   require_x86_64(ix)?;
   let disconnect = ix
      .literal(b"call_idle_disconnect")
      .one("call_idle_disconnect")?;
   let spawners = future_spawners(ix, disconnect.start);
   if spawners.is_empty() {
      return Err("no spawner found for call_idle_disconnect future".to_owned());
   }

   let mut excluded = HashSet::with_capacity(spawners.len() + 1);
   excluded.insert(disconnect.start);
   excluded.extend(spawners.iter().map(|func| func.start));

   // Pass 1: `CallIdleManager::start` is out of line, so entry points are
   // `{disconnect}` union the callers of each spawner (keeping a 0-caller
   // spawner directly).
   let mut entry_points = HashSet::from([disconnect.start]);
   for spawner in &spawners {
      let direct = spawner.callers();
      if direct.is_empty() {
         entry_points.insert(spawner.start);
      } else {
         entry_points.extend(direct.iter().map(|func| func.start));
      }
   }
   let mut candidates = exclusive_callees(ix, disconnect, &entry_points, &excluded);

   // Pass 2: `CallIdleManager::start` was fully inlined into its callers, so
   // use a clean `{disconnect}` union `spawners` set with no grand-callers from
   // Pass 1.
   if candidates.is_empty() {
      let mut spawner_entries = HashSet::with_capacity(spawners.len() + 1);
      spawner_entries.insert(disconnect.start);
      spawner_entries.extend(spawners.iter().map(|func| func.start));
      candidates = exclusive_callees(ix, disconnect, &spawner_entries, &excluded);
   }

   // Pass 3: partial inlining where `spawners` mixes out-of-line `start` with
   // entry points that inlined it.
   if candidates.is_empty() && spawners.len() >= 2 {
      candidates = partial_inline_callees(ix, disconnect, &spawners, &excluded);
   }

   // Pass 4: out-of-line `Box::pin::<F>` helper (`<= MAX_BOXER_SIZE` bytes)
   // called by `CallIdleManager::start`.
   if candidates.is_empty() {
      candidates = unboxed_spawner_callees(ix, disconnect, &spawners, &excluded);
   }

   one("DM call idle check", &candidates)
}

/// Locates both `guild_afk_timeout` callbacks (`"afk move"` and
/// `"afk disconnect"`), scanning tracing metadata once.
pub fn guild_afk(ix: &Index<'_>) -> Found<GuildAfk> {
   require_x86_64(ix)?;
   let traced = ix.tracing("libdiscord_ops_voice::guild_afk_timeout");
   if traced.is_empty() {
      return Err("no libdiscord_ops_voice::guild_afk_timeout tracing callsite found".to_owned());
   }
   let move_cb = guild_afk_callback(ix, &traced, b"afk move", "guild AFK move")?;
   let disconnect = guild_afk_callback(ix, &traced, b"afk disconnect", "guild AFK disconnect")?;
   if move_cb == disconnect {
      return Err(format!(
         "guild AFK move and disconnect resolved to the same address {move_cb:#x}"
      ));
   }
   Ok(GuildAfk {
      move_cb,
      disconnect,
   })
}

/// Whether `vtable` holds a valid 4-word `dyn Future` vtable
/// `[drop_in_place, size, align, poll]`.
fn is_future_vtable(ix: &Index<'_>, vtable: usize) -> bool {
   let width = ix.image.pointer_width;
   if !vtable.is_multiple_of(width) {
      return false;
   }
   let (Some(drop_fn), Some(size), Some(align), Some(poll_fn)) = (
      ix.image.read_usize(vtable),
      ix.image.read_usize(vtable + width),
      ix.image.read_usize(vtable + 2 * width),
      ix.image.read_usize(vtable + 3 * width),
   ) else {
      return false;
   };
   let valid_drop = drop_fn == 0 || ix.image.is_code(drop_fn);
   let valid_layout = size <= MAX_FUTURE_SIZE
      && align.is_power_of_two()
      && align <= MAX_FUTURE_ALIGN
      && size.is_multiple_of(align);
   valid_drop && valid_layout && ix.image.is_code(poll_fn)
}

/// Whether `func` sits at slot 3 (`+ 3 * width`) of any 4-word `dyn Future`
/// vtable in non-executable image data.
fn is_future_poll(ix: &Index<'_>, func: usize) -> bool {
   let width = ix.image.pointer_width;
   ix.image.pointers_to(func).into_iter().any(|slot| {
      slot
         .checked_sub(3 * width)
         .is_some_and(|vtable| is_future_vtable(ix, vtable))
   })
}

/// Functions that construct a `dyn Future` whose `poll` is `poll_fn` (loading
/// its 4-word vtable `[drop_in_place, size, align, poll]` directly or through
/// a `.got` slot), plus any direct callers of `poll_fn`.
fn future_spawners<'ix>(ix: &'ix Index<'ix>, poll_fn: usize) -> Vec<Func<'ix>> {
   let width = ix.image.pointer_width;
   let mut starts = Vec::new();
   for slot in ix.image.pointers_to(poll_fn) {
      let Some(vtable) = slot.checked_sub(3 * width) else {
         continue;
      };
      if !is_future_vtable(ix, vtable) {
         continue;
      }
      starts.extend(ix.loaders(vtable..vtable + 1).iter().map(|func| func.start));
      for got in ix.image.pointers_to(vtable) {
         starts.extend(ix.loaders(got..got + 1).iter().map(|func| func.start));
      }
   }
   starts.extend(
      ix.call_sites(poll_fn)
         .into_iter()
         .filter_map(|site| Some(ix.function(site)?.start)),
   );
   starts.sort_unstable();
   starts.dedup();
   starts
      .into_iter()
      .filter_map(|start| ix.func(start).ok())
      .collect()
}

/// Distinct callees of `disconnect` (not in `excluded`) called at least twice,
/// exclusively by functions in `entry_points`, and whose callers branch on a
/// returned flag rather than dereferencing a pointer or using `sret`.
fn exclusive_callees(
   ix: &Index<'_>,
   disconnect: Func<'_>,
   entry_points: &HashSet<usize>,
   excluded: &HashSet<usize>,
) -> Vec<usize> {
   let mut targets = disconnect.calls();
   targets.sort_unstable();
   targets.dedup();
   targets
      .into_iter()
      .filter(|&target| {
         if excluded.contains(&target) {
            return false;
         }
         let Ok(func) = ix.func(target) else {
            return false;
         };
         let callers = func.callers();
         callers.len() >= 2
            && callers
               .iter()
               .all(|caller| entry_points.contains(&caller.start))
            && returns_flag_to_callers(ix, disconnect, target)
      })
      .collect()
}

/// Fallback for partial inlining of `CallIdleManager::start`: spawners that
/// directly call a candidate contribute themselves (avoiding grand-caller
/// pollution), other spawners contribute their callers, and the candidate must
/// be called from both sides.
fn partial_inline_callees(
   ix: &Index<'_>,
   disconnect: Func<'_>,
   spawners: &[Func<'_>],
   excluded: &HashSet<usize>,
) -> Vec<usize> {
   let spawner_callers: Vec<(usize, HashSet<usize>)> = spawners
      .iter()
      .map(|spawner| {
         let direct = spawner.callers().iter().map(|func| func.start).collect();
         (spawner.start, direct)
      })
      .collect();

   let mut targets = disconnect.calls();
   targets.sort_unstable();
   targets.dedup();
   targets
      .into_iter()
      .filter(|&target| {
         if excluded.contains(&target) {
            return false;
         }
         let Ok(func) = ix.func(target) else {
            return false;
         };
         let callers = func.callers();
         if callers.len() < 2 {
            return false;
         }
         let caller_set: HashSet<usize> = callers.iter().map(|caller| caller.start).collect();
         let mut from_spawner = false;
         let mut from_spawner_caller = false;
         let mut allowed = HashSet::from([disconnect.start]);
         for (spawner, direct) in &spawner_callers {
            if caller_set.contains(spawner) {
               from_spawner = true;
               allowed.insert(*spawner);
            } else {
               if direct.iter().any(|caller| caller_set.contains(caller)) {
                  from_spawner_caller = true;
               }
               allowed.extend(direct.iter().copied());
            }
         }
         from_spawner
            && from_spawner_caller
            && caller_set.iter().all(|caller| allowed.contains(caller))
            && returns_flag_to_callers(ix, disconnect, target)
      })
      .collect()
}

/// Fallback when an out-of-line `Box::pin::<F>` helper (`<= MAX_BOXER_SIZE`
/// bytes) sits between `CallIdleManager::start` and the `dyn Future` vtable.
fn unboxed_spawner_callees(
   ix: &Index<'_>,
   disconnect: Func<'_>,
   spawners: &[Func<'_>],
   excluded: &HashSet<usize>,
) -> Vec<usize> {
   let mut unboxed = Vec::new();
   for spawner in spawners {
      if spawner.size() <= MAX_BOXER_SIZE {
         unboxed.extend(spawner.callers());
      }
   }
   if unboxed.is_empty() {
      return Vec::new();
   }
   let mut wider_excluded = excluded.clone();
   let mut entry_points = HashSet::from([disconnect.start]);
   for parent in &unboxed {
      wider_excluded.insert(parent.start);
      entry_points.extend(parent.callers().iter().map(|func| func.start));
   }
   if entry_points.len() < 2 {
      return Vec::new();
   }
   exclusive_callees(ix, disconnect, &entry_points, &wider_excluded)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CallsiteUse {
   TailCall,
   TestsFlag,
   Forwards,
   Other,
}

/// Whether `target`'s callers treat its return value like `Option<ChannelId>`'s
/// register discriminant (testing `al`/`eax`/`rax` and branching in both
/// `disconnect` and at least one other distinct caller, never dereferencing
/// `rax` as a pointer or reading an `sret` buffer instead).
fn returns_flag_to_callers(ix: &Index<'_>, disconnect: Func<'_>, target: usize) -> bool {
   let mut disconnect_tested = false;
   let mut other_caller_tested = false;
   for site in ix.call_sites(target) {
      let Some(caller) = ix.function(site) else {
         return false;
      };
      match callsite_use(ix.image, site, caller.start, caller.end) {
         CallsiteUse::TailCall | CallsiteUse::Forwards => {},
         CallsiteUse::TestsFlag => {
            if caller.start == disconnect.start {
               disconnect_tested = true;
            } else {
               other_caller_tested = true;
            }
         },
         CallsiteUse::Other => return false,
      }
   }
   disconnect_tested && other_caller_tested
}

/// Bit mask for the 64-bit GPR backing `register` (`0..15`), rejecting high
/// 8-bit aliases (`ah`, `ch`, `dh`, `bh`).
fn low_gpr_bit(register: iced_x86::Register) -> Option<u16> {
   use iced_x86::Register;
   if matches!(
      register,
      Register::AH | Register::CH | Register::DH | Register::BH
   ) {
      return None;
   }
   gpr_bit(register)
}

fn gpr_bit(register: iced_x86::Register) -> Option<u16> {
   let full = register.full_register();
   full.is_gpr64().then(|| 1u16 << full.number())
}

fn imm_operand(insn: &iced_x86::Instruction, operand: u32) -> Option<u64> {
   use iced_x86::OpKind;
   matches!(
      insn.op_kind(operand),
      OpKind::Immediate8
         | OpKind::Immediate8to16
         | OpKind::Immediate8to32
         | OpKind::Immediate8to64
         | OpKind::Immediate16
         | OpKind::Immediate32
         | OpKind::Immediate32to64
         | OpKind::Immediate64
   )
   .then(|| insn.immediate(operand))
}

fn uses_reg_in_memory(insn: &iced_x86::Instruction, regs: u16) -> bool {
   gpr_bit(insn.memory_base()).is_some_and(|bit| regs & bit != 0)
      || gpr_bit(insn.memory_index()).is_some_and(|bit| regs & bit != 0)
}

/// Matches a discriminant test on a register in `flag_regs`, returning whether
/// the instruction is a 64-bit zero check (`test r64, r64` or `cmp r64, 0`)
/// that could also test a nullable pointer like `Option<&T>`.
fn flag_test_checks_null_ptr(insn: &iced_x86::Instruction, flag_regs: u16) -> Option<bool> {
   use iced_x86::{
      Mnemonic,
      OpKind,
   };
   if insn.op0_kind() != OpKind::Register {
      return None;
   }
   let reg = insn.op0_register();
   let bit = low_gpr_bit(reg)?;
   if flag_regs & bit == 0 {
      return None;
   }
   let is_wide = reg.size() == 8;
   match insn.mnemonic() {
      Mnemonic::Test if insn.op1_kind() == OpKind::Register && insn.op1_register() == reg => {
         Some(is_wide)
      },
      Mnemonic::Cmp if imm_operand(insn, 1) == Some(0) => Some(is_wide),
      Mnemonic::Test | Mnemonic::And | Mnemonic::Cmp if imm_operand(insn, 1) == Some(1) => {
         Some(false)
      },
      Mnemonic::Bt if imm_operand(insn, 1) == Some(0) => Some(false),
      _ => None,
   }
}

fn consumes_flag(insn: &iced_x86::Instruction) -> bool {
   use iced_x86::{
      FlowControl,
      Mnemonic,
   };
   insn.flow_control() == FlowControl::ConditionalBranch
      || matches!(
         insn.mnemonic(),
         Mnemonic::Sete
            | Mnemonic::Setne
            | Mnemonic::Setb
            | Mnemonic::Setae
            | Mnemonic::Cmove
            | Mnemonic::Cmovne
            | Mnemonic::Cmovb
            | Mnemonic::Cmovae
      )
}

fn update_flag_regs(
   insn: &iced_x86::Instruction,
   info_factory: &mut iced_x86::InstructionInfoFactory,
   flag_regs: &mut u16,
) {
   use iced_x86::{
      Mnemonic,
      OpAccess,
      OpKind,
   };
   if matches!(
      insn.mnemonic(),
      Mnemonic::Mov | Mnemonic::Movzx | Mnemonic::Movsx | Mnemonic::Movsxd
   ) && insn.op0_kind() == OpKind::Register
      && insn.op1_kind() == OpKind::Register
      && let Some(dst) = low_gpr_bit(insn.op0_register())
   {
      if low_gpr_bit(insn.op1_register()).is_some_and(|src| *flag_regs & src != 0) {
         *flag_regs |= dst;
      } else {
         *flag_regs &= !dst;
      }
      return;
   }
   for used in info_factory.info(insn).used_registers() {
      if matches!(
         used.access(),
         OpAccess::Write
            | OpAccess::CondWrite
            | OpAccess::ReadWrite
            | OpAccess::ReadCondWrite
      ) && let Some(bit) = gpr_bit(used.register())
      {
         *flag_regs &= !bit;
      }
   }
}

/// Checks whether the non-zero path after a 64-bit `test rax, rax` / `cmp rax,
/// 0` immediately dereferences `rax` (identifying a nullable pointer like
/// `Option<&T>` rather than an integer `Option<ChannelId>`).
fn derefs_flag_on_path(
   image: &Image<'_>,
   start: usize,
   end: usize,
   info_factory: &mut iced_x86::InstructionInfoFactory,
   mut flag_regs: u16,
) -> bool {
   use iced_x86::{
      Decoder,
      DecoderOptions,
      FlowControl,
      Instruction,
      Mnemonic,
   };
   const PEEK: usize = 6;
   let Some(code) = image.read(start, end.saturating_sub(start)) else {
      return false;
   };
   let mut decoder = Decoder::with_ip(64, code, start as u64, DecoderOptions::NONE);
   let mut insn = Instruction::default();
   for _ in 0..PEEK {
      if !decoder.can_decode() {
         break;
      }
      decoder.decode_out(&mut insn);
      if insn.is_invalid() {
         break;
      }
      if insn.mnemonic() == Mnemonic::Nop {
         continue;
      }
      if uses_reg_in_memory(&insn, flag_regs) {
         return true;
      }
      if insn.flow_control() != FlowControl::Next {
         break;
      }
      update_flag_regs(&insn, info_factory, &mut flag_regs);
      if flag_regs == 0 {
         break;
      }
   }
   false
}

/// Classifies how the caller at `site` consumes the return value of a call.
fn callsite_use(
   image: &Image<'_>,
   site: usize,
   caller_start: usize,
   caller_end: usize,
) -> CallsiteUse {
   use iced_x86::{
      Decoder,
      DecoderOptions,
      FlowControl,
      Instruction,
      InstructionInfoFactory,
      Mnemonic,
   };
   const WINDOW: usize = 12;

   let Some(code) = image.read(site, caller_end.saturating_sub(site)) else {
      return CallsiteUse::Other;
   };
   let mut decoder = Decoder::with_ip(64, code, site as u64, DecoderOptions::NONE);
   let mut insn = Instruction::default();
   if !decoder.can_decode() {
      return CallsiteUse::Other;
   }
   decoder.decode_out(&mut insn);
   if insn.is_invalid() {
      return CallsiteUse::Other;
   }
   match insn.flow_control() {
      FlowControl::Call | FlowControl::IndirectCall => {},
      FlowControl::UnconditionalBranch | FlowControl::IndirectBranch => {
         return CallsiteUse::TailCall;
      },
      _ => return CallsiteUse::Other,
   }

   let mut info_factory = InstructionInfoFactory::new();
   let mut flag_regs: u16 = 1 << 0;
   let mut tested_null_ptr: Option<bool> = None;

   for _ in 0..WINDOW {
      if !decoder.can_decode() {
         break;
      }
      decoder.decode_out(&mut insn);
      if insn.is_invalid() {
         break;
      }
      if insn.mnemonic() == Mnemonic::Nop {
         continue;
      }

      if let Some(null_ptr_test) = tested_null_ptr {
         if consumes_flag(&insn) {
            if null_ptr_test {
               let nonzero_path = match insn.mnemonic() {
                  Mnemonic::Jne => usize::try_from(insn.near_branch_target())
                     .ok()
                     .filter(|target| (caller_start..caller_end).contains(target)),
                  Mnemonic::Je => usize::try_from(insn.next_ip()).ok(),
                  _ => None,
               };
               if let Some(path) = nonzero_path
                  && derefs_flag_on_path(image, path, caller_end, &mut info_factory, flag_regs)
               {
                  return CallsiteUse::Other;
               }
            }
            return CallsiteUse::TestsFlag;
         }
         if insn.rflags_modified() != 0 {
            tested_null_ptr = None;
         }
      }

      if uses_reg_in_memory(&insn, flag_regs) {
         return CallsiteUse::Other;
      }
      if let Some(null_ptr_test) = flag_test_checks_null_ptr(&insn, flag_regs) {
         tested_null_ptr = Some(null_ptr_test);
         continue;
      }

      match insn.flow_control() {
         FlowControl::Return => {
            return if flag_regs & 1 != 0 {
               CallsiteUse::Forwards
            } else {
               CallsiteUse::Other
            };
         },
         FlowControl::Call
         | FlowControl::IndirectCall
         | FlowControl::UnconditionalBranch
         | FlowControl::IndirectBranch => break,
         _ => {},
      }

      update_flag_regs(&insn, &mut info_factory, &mut flag_regs);
      if flag_regs == 0 {
         return CallsiteUse::Other;
      }
   }
   CallsiteUse::Other
}

/// The unique `libdiscord_ops_voice::guild_afk_timeout` tracing function that
/// also loads `marker` (`"afk move"` or `"afk disconnect"`), rejecting any
/// `Future::poll` target (either sitting in a 4-word `dyn Future` vtable or
/// lacking an external direct/GOT caller).
fn guild_afk_callback(
   ix: &Index<'_>,
   traced: &Funcs<'_>,
   marker: &[u8],
   what: &str,
) -> Found<usize> {
   let func = ix.literal(marker).and(traced).one(what)?;
   if is_future_poll(ix, func.start) {
      return Err(format!(
         "{what} at {func:?} sits in a Future vtable (likely inlined into Future::poll)"
      ));
   }
   if !func
      .callers()
      .iter()
      .any(|caller| caller.start != func.start)
   {
      return Err(format!(
         "{what} at {func:?} has no direct callers (likely inlined into Future::poll)"
      ));
   }
   Ok(func.start)
}

#[cfg(test)]
mod tests {
   use std::borrow::Cow;

   use phoenix_hook::image::{
      Image,
      Segment,
   };

   use super::*;
   use crate::index::Isa;

   const IMAGE_BASE: usize = 0x1000_0000;
   const TEXT_BASE: usize = IMAGE_BASE + 0x1000;
   const RDATA_BASE: usize = IMAGE_BASE + 0x1_0000;

   struct SyntheticImage {
      text:  Vec<u8>,
      rdata: Vec<u8>,
      funcs: Vec<(usize, usize)>,
   }

   impl SyntheticImage {
      fn new() -> Self {
         Self {
            text:  vec![0x90; 0x1000],
            rdata: vec![0; 0x2000],
            funcs: Vec::new(),
         }
      }

      fn put_bytes(&mut self, rdata_off: usize, bytes: &[u8]) -> usize {
         self.rdata[rdata_off..rdata_off + bytes.len()].copy_from_slice(bytes);
         RDATA_BASE + rdata_off
      }

      fn put_u64(&mut self, rdata_off: usize, value: u64) -> usize {
         self.rdata[rdata_off..rdata_off + 8].copy_from_slice(&value.to_le_bytes());
         RDATA_BASE + rdata_off
      }

      fn put_u32(&mut self, rdata_off: usize, value: u32) -> usize {
         self.rdata[rdata_off..rdata_off + 4].copy_from_slice(&value.to_le_bytes());
         RDATA_BASE + rdata_off
      }

      fn put_i32(&mut self, rdata_off: usize, value: i32) -> usize {
         self.rdata[rdata_off..rdata_off + 4].copy_from_slice(&value.to_le_bytes());
         RDATA_BASE + rdata_off
      }

      fn put_func(&mut self, text_off: usize, len: usize, code: &[u8]) -> usize {
         assert!(code.len() <= len);
         self.text[text_off..text_off + code.len()].copy_from_slice(code);
         let va = TEXT_BASE + text_off;
         self.funcs.push((va, len));
         va
      }

      fn put_vtable(
         &mut self,
         rdata_off: usize,
         drop_fn: usize,
         size: usize,
         align: usize,
         poll_fn: usize,
      ) -> usize {
         let vtable = self.put_u64(rdata_off, drop_fn as u64);
         self.put_u64(rdata_off + 0x08, size as u64);
         self.put_u64(rdata_off + 0x10, align as u64);
         self.put_u64(rdata_off + 0x18, poll_fn as u64);
         vtable
      }

      /// Emits a `tracing` metadata + callsite pair for `target_va` and
      /// returns the callsite address loaded by code.
      fn put_tracing_callsite(
         &mut self,
         meta_off: usize,
         callsite_off: usize,
         target_va: usize,
         target_len: usize,
      ) -> usize {
         let meta_va = RDATA_BASE + meta_off;
         let callsite_va = RDATA_BASE + callsite_off;
         self.put_u64(meta_off + 0x10, target_va as u64);
         self.put_u64(meta_off + 0x18, target_len as u64);
         self.put_u64(meta_off + 0x20, callsite_va as u64);
         self.put_u64(callsite_off, meta_va as u64);
         callsite_va
      }

      /// Builds a Win64 PE image with `.pdata` entries relative to `IMAGE_BASE`.
      fn build_pe(&mut self, pdata_off: usize) -> Image<'_> {
         self.funcs.sort_unstable();
         let funcs = self.funcs.clone();
         let mut len = 0;
         for &(va, size) in &funcs {
            let start = u32::try_from(va - IMAGE_BASE).expect("start rva fits u32");
            let end = u32::try_from(va + size - IMAGE_BASE).expect("end rva fits u32");
            let at = pdata_off + len;
            self.put_u32(at, start);
            self.put_u32(at + 4, end);
            self.put_u32(at + 8, 0);
            len += 12;
         }
         Image {
            path:            "Discord.exe".to_owned(),
            build_id:        None,
            segments:        vec![
               Segment {
                  addr:       TEXT_BASE,
                  bytes:      Cow::Borrowed(&self.text),
                  executable: true,
                  writable:   false,
               },
               Segment {
                  addr:       RDATA_BASE,
                  bytes:      Cow::Borrowed(&self.rdata),
                  executable: false,
                  writable:   false,
               },
            ],
            eh_frame_hdr:    None,
            arm_exidx:       None,
            pdata:           Some((IMAGE_BASE, RDATA_BASE + pdata_off, len)),
            pointer_width:   8,
            function_starts: None,
         }
      }

      /// Builds a Linux x86-64 ELF image with a real `.eh_frame_hdr` search
      /// table, CIE (`zR`, `DW_EH_PE_pcrel | DW_EH_PE_sdata4`), and FDEs.
      fn build_elf(&mut self, eh_off: usize) -> Image<'_> {
         self.funcs.sort_unstable();
         let funcs = self.funcs.clone();
         let count = funcs.len();

         // CIE (20 bytes) at `eh_off`, followed by `count` FDEs (20 bytes each),
         // followed by `.eh_frame_hdr`.
         let cie_off = eh_off;
         let cie_va = RDATA_BASE + cie_off;
         self.put_u32(cie_off, 16); // length
         self.put_u32(cie_off + 4, 0); // CIE_id = 0
         self.rdata[cie_off + 8] = 1; // version = 1
         self.rdata[cie_off + 9..cie_off + 12].copy_from_slice(b"zR\0");
         self.rdata[cie_off + 12] = 1; // code alignment
         self.rdata[cie_off + 13] = 1; // data alignment
         self.rdata[cie_off + 14] = 16; // return address register
         self.rdata[cie_off + 15] = 1; // augmentation data len
         self.rdata[cie_off + 16] = 0x1B; // DW_EH_PE_pcrel | DW_EH_PE_sdata4

         let first_fde = cie_off + 20;
         let mut fde_vas = Vec::with_capacity(count);
         for (idx, &(va, size)) in funcs.iter().enumerate() {
            let fde_off = first_fde + idx * 20;
            let fde_va = RDATA_BASE + fde_off;
            let cie_ptr = u32::try_from((fde_va + 4) - cie_va).expect("cie_ptr fits u32");
            let pc_begin = i32::try_from(va.cast_signed() - (fde_va + 8).cast_signed())
               .expect("pc_begin fits i32");
            let pc_range = i32::try_from(size).expect("pc_range fits i32");
            self.put_u32(fde_off, 16);
            self.put_u32(fde_off + 4, cie_ptr);
            self.put_i32(fde_off + 8, pc_begin);
            self.put_i32(fde_off + 12, pc_range);
            self.put_u32(fde_off + 16, 0);
            fde_vas.push(fde_va);
         }

         let hdr_off = first_fde + count * 20;
         let hdr_va = RDATA_BASE + hdr_off;
         self.rdata[hdr_off..hdr_off + 4].copy_from_slice(&[1, 0x1B, 0x03, 0x3B]);
         let eh_ptr = i32::try_from(cie_va.cast_signed() - (hdr_va + 4).cast_signed())
            .expect("eh_ptr fits i32");
         self.put_i32(hdr_off + 4, eh_ptr);
         self.put_i32(hdr_off + 8, i32::try_from(count).expect("count fits i32"));
         for (idx, (&(va, _), fde_va)) in funcs.iter().zip(fde_vas).enumerate() {
            let entry = hdr_off + 12 + idx * 8;
            let rel_fn = i32::try_from(va.cast_signed() - hdr_va.cast_signed())
               .expect("rel_fn fits i32");
            let rel_fde = i32::try_from(fde_va.cast_signed() - hdr_va.cast_signed())
               .expect("rel_fde fits i32");
            self.put_i32(entry, rel_fn);
            self.put_i32(entry + 4, rel_fde);
         }

         Image {
            path:            "discord-phoenix".to_owned(),
            build_id:        None,
            segments:        vec![
               Segment {
                  addr:       TEXT_BASE,
                  bytes:      Cow::Borrowed(&self.text),
                  executable: true,
                  writable:   false,
               },
               Segment {
                  addr:       RDATA_BASE,
                  bytes:      Cow::Borrowed(&self.rdata),
                  executable: false,
                  writable:   false,
               },
            ],
            eh_frame_hdr:    Some(hdr_va),
            arm_exidx:       None,
            pdata:           None,
            pointer_width:   8,
            function_starts: None,
         }
      }
   }

   fn lea_rax(pc: usize, target: usize) -> [u8; 7] {
      let disp = i32::try_from(target.cast_signed() - (pc + 7).cast_signed()).expect("disp32");
      let mut out = [0x48, 0x8D, 0x05, 0, 0, 0, 0];
      out[3..7].copy_from_slice(&disp.to_le_bytes());
      out
   }

   fn mov_rax_rip(pc: usize, slot: usize) -> [u8; 7] {
      let disp = i32::try_from(slot.cast_signed() - (pc + 7).cast_signed()).expect("disp32");
      let mut out = [0x48, 0x8B, 0x05, 0, 0, 0, 0];
      out[3..7].copy_from_slice(&disp.to_le_bytes());
      out
   }

   fn call_rel(pc: usize, target: usize) -> [u8; 5] {
      let disp = i32::try_from(target.cast_signed() - (pc + 5).cast_signed()).expect("disp32");
      let mut out = [0xE8, 0, 0, 0, 0];
      out[1..5].copy_from_slice(&disp.to_le_bytes());
      out
   }

   fn call_got(pc: usize, slot: usize) -> [u8; 6] {
      let disp = i32::try_from(slot.cast_signed() - (pc + 6).cast_signed()).expect("disp32");
      let mut out = [0xFF, 0x15, 0, 0, 0, 0];
      out[2..6].copy_from_slice(&disp.to_le_bytes());
      out
   }

   fn jmp_got(pc: usize, slot: usize) -> [u8; 6] {
      let disp = i32::try_from(slot.cast_signed() - (pc + 6).cast_signed()).expect("disp32");
      let mut out = [0xFF, 0x25, 0, 0, 0, 0];
      out[2..6].copy_from_slice(&disp.to_le_bytes());
      out
   }

   /// `call target; nop; test al, 1; je +0` (models real `Option<ChannelId>`
   /// callers on Win64/SysV).
   fn push_call_flag(code: &mut Vec<u8>, func_va: usize, target: usize) {
      code.extend_from_slice(&call_rel(func_va + code.len(), target));
      // `nop; test al, 1; je +0`
      code.extend_from_slice(&[0x90, 0xA8, 0x01, 0x74, 0x00]);
   }

   /// `call target; mov r15, rax; lea rdi, [rax + 0x10]` (models real
   /// `Client::extension::<CallIdleManager>` pointer-dereferencing callers).
   fn push_call_ptr(code: &mut Vec<u8>, func_va: usize, target: usize) {
      code.extend_from_slice(&call_rel(func_va + code.len(), target));
      code.extend_from_slice(&[0x49, 0x89, 0xC7, 0x48, 0x8D, 0x78, 0x10]);
   }

   /// `call target; cmp byte ptr [rsp + 0x10], 0; je +0` (models an `sret`
   /// caller reading a stack buffer rather than testing `al`/`eax`/`rax`).
   fn push_call_sret(code: &mut Vec<u8>, func_va: usize, target: usize) {
      code.extend_from_slice(&call_rel(func_va + code.len(), target));
      code.extend_from_slice(&[0x80, 0x7C, 0x24, 0x10, 0x00, 0x74, 0x00]);
   }

   /// `call target; test rax, rax; je +4; mov rcx, [rax + 0x08]` (models a
   /// nullable-pointer `Option<&T>` caller).
   fn push_call_nullable_ptr(code: &mut Vec<u8>, func_va: usize, target: usize) {
      code.extend_from_slice(&call_rel(func_va + code.len(), target));
      code.extend_from_slice(&[0x48, 0x85, 0xC0, 0x74, 0x04, 0x48, 0x8B, 0x48, 0x08]);
   }

   /// 15-byte movable prologue (`push`es + `sub rsp, 0x40`) so `entry_prologue`
   /// accepts callbacks tested through `LOCATORS`.
   const MOVABLE_PROLOGUE: [u8; 15] = [
      0x55, 0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x48, 0x83, 0xEC, 0x40,
   ];

   fn emit_callback(
      img: &mut SyntheticImage,
      text_off: usize,
      callsite_va: usize,
      marker_va: usize,
   ) -> usize {
      let va = TEXT_BASE + text_off;
      let mut code = Vec::from(MOVABLE_PROLOGUE);
      code.extend_from_slice(&lea_rax(va + code.len(), callsite_va));
      code.extend_from_slice(&lea_rax(va + code.len(), marker_va));
      code.push(0xC3);
      img.put_func(text_off, 0x30, &code)
   }

   #[test]
   fn guild_afk_accepts_direct_and_got_called_helpers_with_decoys() {
      let mut synth = SyntheticImage::new();
      let target = b"libdiscord_ops_voice::guild_afk_timeout";
      let target_va = synth.put_bytes(0x00, target);
      let move_str = synth.put_bytes(0x40, b"afk move");
      let disc_str = synth.put_bytes(0x60, b"afk disconnect");
      let other_str = synth.put_bytes(0x80, b"afk timeout armed");

      let cs_move = synth.put_tracing_callsite(0x100, 0x180, target_va, target.len());
      let cs_disc = synth.put_tracing_callsite(0x200, 0x280, target_va, target.len());
      let cs_other = synth.put_tracing_callsite(0x300, 0x380, target_va, target.len());

      let afk_move = emit_callback(&mut synth, 0x00, cs_move, move_str);
      let afk_disc = emit_callback(&mut synth, 0x40, cs_disc, disc_str);
      // Decoy 1: traced function without either marker.
      let traced_decoy = emit_callback(&mut synth, 0x80, cs_other, other_str);
      // Decoy 2: non-traced function loading "afk move".
      let mut nontraced_move_code = Vec::new();
      nontraced_move_code.extend_from_slice(&lea_rax(TEXT_BASE + 0xC0, move_str));
      nontraced_move_code.push(0xC3);
      let nontraced_move = synth.put_func(0xC0, 0x20, &nontraced_move_code);
      // Decoy 3: non-traced function loading "afk disconnect".
      let mut nontraced_disc_code = Vec::new();
      nontraced_disc_code.extend_from_slice(&lea_rax(TEXT_BASE + 0x100, disc_str));
      nontraced_disc_code.push(0xC3);
      let nontraced_disc = synth.put_func(0x100, 0x20, &nontraced_disc_code);

      // Direct callers for `afk_move` and all decoys.
      let mut poll_move = Vec::new();
      poll_move.extend_from_slice(&call_rel(TEXT_BASE + 0x140, afk_move));
      poll_move.extend_from_slice(&call_rel(TEXT_BASE + 0x140 + poll_move.len(), traced_decoy));
      poll_move.extend_from_slice(&call_rel(
         TEXT_BASE + 0x140 + poll_move.len(),
         nontraced_move,
      ));
      poll_move.extend_from_slice(&call_rel(
         TEXT_BASE + 0x140 + poll_move.len(),
         nontraced_disc,
      ));
      poll_move.push(0xC3);
      synth.put_func(0x140, 0x40, &poll_move);

      // GOT-indirect caller for `afk_disconnect`.
      let got_slot = synth.put_u64(0x400, afk_disc as u64);
      let mut poll_disc = Vec::new();
      poll_disc.extend_from_slice(&call_got(TEXT_BASE + 0x180, got_slot));
      poll_disc.push(0xC3);
      synth.put_func(0x180, 0x20, &poll_disc);

      let image = synth.build_pe(0x1000);
      let ix = Index::new(&image, Isa::X86_64 { win64: true });
      let found = guild_afk(&ix).expect("should locate both guild AFK callbacks");
      assert_eq!(found.move_cb, afk_move);
      assert_eq!(found.disconnect, afk_disc);
   }

   #[test]
   fn guild_afk_rejects_vtable_future_poll_even_when_directly_called() {
      let target = b"libdiscord_ops_voice::guild_afk_timeout";

      // Case A: 0-caller vtable-only `Future::poll`.
      let mut synth_zero = SyntheticImage::new();
      let target_va = synth_zero.put_bytes(0x00, target);
      let move_str = synth_zero.put_bytes(0x40, b"afk move");
      let disc_str = synth_zero.put_bytes(0x60, b"afk disconnect");
      let cs_move = synth_zero.put_tracing_callsite(0x100, 0x180, target_va, target.len());
      let cs_disc = synth_zero.put_tracing_callsite(0x200, 0x280, target_va, target.len());

      let inlined_poll = emit_callback(&mut synth_zero, 0x00, cs_move, move_str);
      synth_zero.put_vtable(0x300, 0, 0x38, 8, inlined_poll);

      let afk_disc = emit_callback(&mut synth_zero, 0x40, cs_disc, disc_str);
      let mut caller_disc = Vec::new();
      caller_disc.extend_from_slice(&call_rel(TEXT_BASE + 0x80, afk_disc));
      caller_disc.push(0xC3);
      synth_zero.put_func(0x80, 0x20, &caller_disc);

      let image_zero = synth_zero.build_pe(0x1000);
      let ix_zero = Index::new(&image_zero, Isa::X86_64 { win64: true });
      let err_zero = guild_afk(&ix_zero).expect_err("must reject 0-caller Future::poll");
      assert!(
         err_zero.contains("Future vtable"),
         "unexpected error: {err_zero}"
      );

      // Case B: direct-called `Future::poll` sitting at slot 3 of a 4-word
      // `dyn Future` vtable (e.g., wrapper future or devirtualized poll).
      let mut synth_direct = SyntheticImage::new();
      let target_va = synth_direct.put_bytes(0x00, target);
      let move_str = synth_direct.put_bytes(0x40, b"afk move");
      let disc_str = synth_direct.put_bytes(0x60, b"afk disconnect");
      let cs_move = synth_direct.put_tracing_callsite(0x100, 0x180, target_va, target.len());
      let cs_disc = synth_direct.put_tracing_callsite(0x200, 0x280, target_va, target.len());

      let drop_fn = synth_direct.put_func(0x00, 0x10, &[0xC3]);
      let direct_poll = emit_callback(&mut synth_direct, 0x40, cs_move, move_str);
      synth_direct.put_vtable(0x300, drop_fn, 0x38, 8, direct_poll);

      let afk_disc = emit_callback(&mut synth_direct, 0x80, cs_disc, disc_str);
      let mut harness = Vec::new();
      harness.extend_from_slice(&call_rel(TEXT_BASE + 0xC0, direct_poll));
      harness.extend_from_slice(&call_rel(TEXT_BASE + 0xC0 + harness.len(), afk_disc));
      harness.push(0xC3);
      synth_direct.put_func(0xC0, 0x20, &harness);

      let image_direct = synth_direct.build_pe(0x1000);
      let ix_direct = Index::new(&image_direct, Isa::X86_64 { win64: true });
      let err_direct = guild_afk(&ix_direct).expect_err("must reject direct-called Future::poll");
      assert!(
         err_direct.contains("Future vtable"),
         "unexpected error: {err_direct}"
      );
   }

   #[test]
   fn guild_afk_fails_closed_on_ambiguity_self_recursion_and_merged_callbacks() {
      let target = b"libdiscord_ops_voice::guild_afk_timeout";

      // Case A: filter-before-`one` ambiguity `{vtable-only Future::poll, other
      // traced caller}` must fail with `matched 2 times`, never hooking the
      // wrong caller.
      let mut amb = SyntheticImage::new();
      let target_va = amb.put_bytes(0x00, target);
      let move_str = amb.put_bytes(0x40, b"afk move");
      let cancel_move_str = amb.put_bytes(0x60, b"cancel afk move");
      let disc_str = amb.put_bytes(0x90, b"afk disconnect");
      let cs_a = amb.put_tracing_callsite(0x100, 0x180, target_va, target.len());
      let cs_b = amb.put_tracing_callsite(0x200, 0x280, target_va, target.len());
      let cs_c = amb.put_tracing_callsite(0x300, 0x380, target_va, target.len());

      let vtable_poll = emit_callback(&mut amb, 0x00, cs_a, move_str);
      amb.put_vtable(0x400, 0, 0x38, 8, vtable_poll);
      let other_func = emit_callback(&mut amb, 0x40, cs_b, cancel_move_str);
      let afk_disc = emit_callback(&mut amb, 0x80, cs_c, disc_str);

      let mut caller = Vec::new();
      caller.extend_from_slice(&call_rel(TEXT_BASE + 0xC0, other_func));
      caller.extend_from_slice(&call_rel(TEXT_BASE + 0xC0 + caller.len(), afk_disc));
      caller.push(0xC3);
      amb.put_func(0xC0, 0x20, &caller);

      let amb_img = amb.build_pe(0x1000);
      let amb_ix = Index::new(&amb_img, Isa::X86_64 { win64: true });
      let err = guild_afk(&amb_ix).expect_err("ambiguity must fail closed");
      assert!(err.contains("matched 2 times"), "unexpected error: {err}");

      // Case B: self-recursive-only function (only caller is itself) rejected.
      let mut self_rec = SyntheticImage::new();
      let target_va = self_rec.put_bytes(0x00, target);
      let move_str = self_rec.put_bytes(0x40, b"afk move");
      let disc_str = self_rec.put_bytes(0x60, b"afk disconnect");
      let cs_move = self_rec.put_tracing_callsite(0x100, 0x180, target_va, target.len());
      let cs_disc = self_rec.put_tracing_callsite(0x200, 0x280, target_va, target.len());

      let self_va = TEXT_BASE;
      let mut self_code = Vec::new();
      self_code.extend_from_slice(&lea_rax(self_va, cs_move));
      self_code.extend_from_slice(&lea_rax(self_va + self_code.len(), move_str));
      self_code.extend_from_slice(&call_rel(self_va + self_code.len(), self_va));
      self_code.push(0xC3);
      self_rec.put_func(0x00, 0x30, &self_code);

      let afk_disc = emit_callback(&mut self_rec, 0x40, cs_disc, disc_str);
      let mut disc_caller = Vec::new();
      disc_caller.extend_from_slice(&call_rel(TEXT_BASE + 0x80, afk_disc));
      disc_caller.push(0xC3);
      self_rec.put_func(0x80, 0x20, &disc_caller);

      let self_img = self_rec.build_pe(0x1000);
      let self_ix = Index::new(&self_img, Isa::X86_64 { win64: true });
      let err = guild_afk(&self_ix).expect_err("self-recursive-only func must be rejected");
      assert!(err.contains("no direct callers"), "unexpected error: {err}");

      // Case C: `move_cb == disconnect` rejected inside `guild_afk()`.
      let mut merged = SyntheticImage::new();
      let target_va = merged.put_bytes(0x00, target);
      let move_str = merged.put_bytes(0x40, b"afk move");
      let disc_str = merged.put_bytes(0x60, b"afk disconnect");
      let cs = merged.put_tracing_callsite(0x100, 0x180, target_va, target.len());

      let merged_va = TEXT_BASE;
      let mut merged_code = Vec::new();
      merged_code.extend_from_slice(&lea_rax(merged_va, cs));
      merged_code.extend_from_slice(&lea_rax(merged_va + merged_code.len(), move_str));
      merged_code.extend_from_slice(&lea_rax(merged_va + merged_code.len(), disc_str));
      merged_code.push(0xC3);
      merged.put_func(0x00, 0x30, &merged_code);

      let mut caller = Vec::new();
      caller.extend_from_slice(&call_rel(TEXT_BASE + 0x40, merged_va));
      caller.push(0xC3);
      merged.put_func(0x40, 0x20, &caller);

      let merged_img = merged.build_pe(0x1000);
      let merged_ix = Index::new(&merged_img, Isa::X86_64 { win64: true });
      let err = guild_afk(&merged_ix).expect_err("merged move/disconnect must be rejected");
      assert!(err.contains("same address"), "unexpected error: {err}");
   }

   #[test]
   fn dm_idle_locates_with_inlined_caller_and_no_experiment_string() {
      let mut synth = SyntheticImage::new();
      let disc_str = synth.put_bytes(0x00, b"call_idle_disconnect");

      let dm_check = synth.put_func(0x00, 0x20, &[0xC3]);
      let get_mgr = synth.put_func(0x20, 0x20, &[0xC3]);
      let local_helper = synth.put_func(0x40, 0x20, &[0xC3]);
      let shared_helper = synth.put_func(0x60, 0x20, &[0xC3]);
      let drop_future = synth.put_func(0x80, 0x20, &[0xC3]);

      // `disconnect` calls `get_mgr` (pointer), `dm_check` (twice, testing
      // callee dedup), `local_helper` (1 caller), and `shared_helper` (called
      // outside CallIdleManager too).
      let disc_off = 0x100;
      let disc_va = TEXT_BASE + disc_off;
      let mut disc_code = Vec::new();
      push_call_ptr(&mut disc_code, disc_va, get_mgr);
      push_call_flag(&mut disc_code, disc_va, dm_check);
      push_call_flag(&mut disc_code, disc_va, dm_check);
      disc_code.extend_from_slice(&lea_rax(disc_va + disc_code.len(), disc_str));
      push_call_flag(&mut disc_code, disc_va, local_helper);
      push_call_flag(&mut disc_code, disc_va, shared_helper);
      disc_code.push(0xC3);
      synth.put_func(disc_off, 0x60, &disc_code);

      let vtable_va = synth.put_vtable(0x100, drop_future, 0x38, 8, disc_va);

      let start_off = 0x180;
      let start_va = TEXT_BASE + start_off;
      let mut start_code = Vec::new();
      push_call_ptr(&mut start_code, start_va, get_mgr);
      start_code.extend_from_slice(&lea_rax(start_va + start_code.len(), vtable_va));
      start_code.push(0xC3);
      synth.put_func(start_off, 0xA0, &start_code);

      // `caller_a` and `caller_b` call `dm_check`; `caller_c` inlines it.
      for (off, calls_check) in [(0x240, true), (0x280, true), (0x2C0, false)] {
         let va = TEXT_BASE + off;
         let mut code = Vec::new();
         if calls_check {
            push_call_flag(&mut code, va, dm_check);
         }
         code.extend_from_slice(&call_rel(va + code.len(), start_va));
         code.push(0xC3);
         synth.put_func(off, 0x30, &code);
      }

      // Unrelated function calling `shared_helper` so it is excluded.
      let mut other = Vec::new();
      push_call_flag(&mut other, TEXT_BASE + 0x300, shared_helper);
      other.push(0xC3);
      synth.put_func(0x300, 0x20, &other);

      let image = synth.build_pe(0x1000);
      let ix = Index::new(&image, Isa::X86_64 { win64: true });
      assert_eq!(dm_idle(&ix), Ok(dm_check));
   }

   #[test]
   fn dm_idle_locates_when_start_is_inlined_into_callers() {
      let mut synth = SyntheticImage::new();
      let disc_str = synth.put_bytes(0x00, b"call_idle_disconnect");

      let dm_check = synth.put_func(0x00, 0x20, &[0xC3]);
      let get_mgr = synth.put_func(0x20, 0x20, &[0xC3]);
      let grand_polluted = synth.put_func(0x40, 0x20, &[0xC3]);

      let disc_off = 0x80;
      let disc_va = TEXT_BASE + disc_off;
      let mut disc_code = Vec::new();
      push_call_ptr(&mut disc_code, disc_va, get_mgr);
      push_call_flag(&mut disc_code, disc_va, dm_check);
      push_call_flag(&mut disc_code, disc_va, grand_polluted);
      disc_code.extend_from_slice(&lea_rax(disc_va + disc_code.len(), disc_str));
      disc_code.push(0xC3);
      synth.put_func(disc_off, 0x60, &disc_code);

      let vtable_va = synth.put_vtable(0x100, 0, 0x38, 8, disc_va);

      // Both entry points (`spawner_a` and `spawner_b`) inlined
      // `CallIdleManager::start` (loading the vtable directly and calling
      // `get_mgr`), call `dm_check`, and have external callers (`outer_a`,
      // `outer_b`).
      let mut spawner_vas = Vec::new();
      for off in [0x100, 0x1A0] {
         let va = TEXT_BASE + off;
         let mut code = Vec::new();
         push_call_flag(&mut code, va, dm_check);
         push_call_ptr(&mut code, va, get_mgr);
         code.extend_from_slice(&lea_rax(va + code.len(), vtable_va));
         code.push(0xC3);
         spawner_vas.push(synth.put_func(off, 0x90, &code));
      }

      // `outer_a` calls `spawner_a` and also calls `grand_polluted` (which is
      // also called by `spawner_a` so Pass 1 misses it, and Pass 2 must NOT
      // retain `outer_a` as a grand-caller or `grand_polluted` would collide).
      let mut outer_a = Vec::new();
      outer_a.extend_from_slice(&call_rel(TEXT_BASE + 0x240, spawner_vas[0]));
      push_call_flag(&mut outer_a, TEXT_BASE + 0x240, grand_polluted);
      outer_a.push(0xC3);
      synth.put_func(0x240, 0x30, &outer_a);

      let mut outer_b = Vec::new();
      outer_b.extend_from_slice(&call_rel(TEXT_BASE + 0x280, spawner_vas[1]));
      outer_b.push(0xC3);
      synth.put_func(0x280, 0x20, &outer_b);

      // Extra caller on `grand_polluted` inside `spawner_a` would mean
      // callers = {disconnect, outer_a, spawner_a}; adding a separate caller in
      // `spawner_b` keeps `grand_polluted` out of Pass 1 while testing Pass-2
      // grand-caller exclusion (`outer_a` not carried into Pass 2!).
      let mut extra = Vec::new();
      push_call_flag(&mut extra, TEXT_BASE + 0x2C0, grand_polluted);
      extra.push(0xC3);
      synth.put_func(0x2C0, 0x20, &extra);

      let image = synth.build_pe(0x1000);
      let ix = Index::new(&image, Isa::X86_64 { win64: true });
      assert_eq!(dm_idle(&ix), Ok(dm_check));
   }

   #[test]
   fn dm_idle_pass2_rejects_get_mgr_sret_void_and_nullable_ptr() {
      let mut synth = SyntheticImage::new();
      let disc_str = synth.put_bytes(0x00, b"call_idle_disconnect");

      let dm_check = synth.put_func(0x00, 0x20, &[0xC3]);
      let get_mgr = synth.put_func(0x20, 0x20, &[0xC3]);
      let sret_fn = synth.put_func(0x40, 0x20, &[0xC3]);
      let void_fn = synth.put_func(0x60, 0x20, &[0xC3]);
      let opt_ref = synth.put_func(0x80, 0x20, &[0xC3]);

      // `disconnect` calls `dm_check` AND four competing helpers shared with
      // `start`: `get_mgr` (pointer), `sret_fn`, `void_fn`, and `opt_ref`
      // (`Option<&T>` nullable pointer dereferenced after `test rax, rax`).
      let disc_off = 0x100;
      let disc_va = TEXT_BASE + disc_off;
      let mut disc_code = Vec::new();
      push_call_flag(&mut disc_code, disc_va, dm_check);
      push_call_ptr(&mut disc_code, disc_va, get_mgr);
      push_call_sret(&mut disc_code, disc_va, sret_fn);
      disc_code.extend_from_slice(&call_rel(disc_va + disc_code.len(), void_fn));
      push_call_nullable_ptr(&mut disc_code, disc_va, opt_ref);
      disc_code.extend_from_slice(&lea_rax(disc_va + disc_code.len(), disc_str));
      disc_code.push(0xC3);
      synth.put_func(disc_off, 0x80, &disc_code);

      let vtable_va = synth.put_vtable(0x100, 0, 0x38, 8, disc_va);

      // `start` is > MAX_BOXER_SIZE and calls all four competing helpers.
      let start_off = 0x1A0;
      let start_va = TEXT_BASE + start_off;
      let mut start_code = Vec::new();
      push_call_ptr(&mut start_code, start_va, get_mgr);
      push_call_sret(&mut start_code, start_va, sret_fn);
      start_code.extend_from_slice(&call_rel(start_va + start_code.len(), void_fn));
      push_call_nullable_ptr(&mut start_code, start_va, opt_ref);
      start_code.extend_from_slice(&lea_rax(start_va + start_code.len(), vtable_va));
      start_code.push(0xC3);
      synth.put_func(start_off, 0xA0, &start_code);

      // `caller_a` calls `start` (inlining `dm_check`, so `dm_check` misses
      // Pass 1 because it only has 1 caller: `disconnect`). Pass 2 MUST fail
      // closed instead of returning `get_mgr`, `sret_fn`, `void_fn`, or
      // `opt_ref`.
      let mut caller_a = Vec::new();
      caller_a.extend_from_slice(&call_rel(TEXT_BASE + 0x260, start_va));
      caller_a.push(0xC3);
      synth.put_func(0x260, 0x20, &caller_a);

      let image = synth.build_pe(0x1000);
      let ix = Index::new(&image, Isa::X86_64 { win64: true });
      let err = dm_idle(&ix).expect_err("must not false-positive on get_mgr/sret/void/opt_ref");
      assert!(err.contains("matched 0 times"), "unexpected error: {err}");
   }

   #[test]
   fn dm_idle_excludes_disconnect_and_spawners_from_candidates() {
      let mut synth = SyntheticImage::new();
      let disc_str = synth.put_bytes(0x00, b"call_idle_disconnect");

      let disc_off = 0x00;
      let disc_va = TEXT_BASE + disc_off;
      let start_off = 0x80;
      let start_va = TEXT_BASE + start_off;

      // `disconnect` calls BOTH `start` (tautological spawner match!) and
      // itself (self-recursion), both followed by `test al, 1; je +0`.
      let mut disc_code = Vec::new();
      push_call_flag(&mut disc_code, disc_va, start_va);
      push_call_flag(&mut disc_code, disc_va, disc_va);
      disc_code.extend_from_slice(&lea_rax(disc_va + disc_code.len(), disc_str));
      disc_code.push(0xC3);
      synth.put_func(disc_off, 0x60, &disc_code);

      let vtable_va = synth.put_vtable(0x100, 0, 0x38, 8, disc_va);

      let mut start_code = Vec::new();
      start_code.extend_from_slice(&lea_rax(start_va, vtable_va));
      start_code.push(0xC3);
      synth.put_func(start_off, 0xA0, &start_code);

      // `caller` calls `start` (testing `al`) and `disconnect` (testing `al`).
      let mut caller = Vec::new();
      push_call_flag(&mut caller, TEXT_BASE + 0x140, start_va);
      push_call_flag(&mut caller, TEXT_BASE + 0x140, disc_va);
      caller.push(0xC3);
      synth.put_func(0x140, 0x30, &caller);

      let image = synth.build_pe(0x1000);
      let ix = Index::new(&image, Isa::X86_64 { win64: true });
      let err = dm_idle(&ix).expect_err("must exclude disconnect and spawners");
      assert!(err.contains("matched 0 times"), "unexpected error: {err}");
   }

   #[test]
   fn dm_idle_handles_partial_start_inlining_and_out_of_line_box_pin() {
      // Case A: Partial `start` inlining (`spawners = [start, caller_c]`,
      // `caller_a`/`caller_b` call `start`, `caller_c` inlined `start` and has
      // an unrelated grand-caller `outer_c`, plus `get_mgr`).
      let mut partial = SyntheticImage::new();
      let disc_str = partial.put_bytes(0x00, b"call_idle_disconnect");
      let dm_check = partial.put_func(0x00, 0x20, &[0xC3]);
      let get_mgr = partial.put_func(0x20, 0x20, &[0xC3]);
      let gc_helper = partial.put_func(0x40, 0x20, &[0xC3]);

      let disc_va = TEXT_BASE + 0x80;
      let mut disc_code = Vec::new();
      push_call_flag(&mut disc_code, disc_va, dm_check);
      push_call_ptr(&mut disc_code, disc_va, get_mgr);
      push_call_flag(&mut disc_code, disc_va, gc_helper);
      disc_code.extend_from_slice(&lea_rax(disc_va + disc_code.len(), disc_str));
      disc_code.push(0xC3);
      partial.put_func(0x80, 0x60, &disc_code);

      let vtable_va = partial.put_vtable(0x100, 0, 0x38, 8, disc_va);

      let start_va = TEXT_BASE + 0x100;
      let mut start_code = Vec::new();
      push_call_ptr(&mut start_code, start_va, get_mgr);
      start_code.extend_from_slice(&lea_rax(start_va + start_code.len(), vtable_va));
      start_code.push(0xC3);
      partial.put_func(0x100, 0xA0, &start_code);

      // `caller_a` and `caller_b` call `dm_check` and out-of-line `start`.
      for off in [0x1C0, 0x200] {
         let va = TEXT_BASE + off;
         let mut code = Vec::new();
         push_call_flag(&mut code, va, dm_check);
         code.extend_from_slice(&call_rel(va + code.len(), start_va));
         code.push(0xC3);
         partial.put_func(off, 0x30, &code);
      }

      // `caller_c` inlined `start` (loads vtable and calls `get_mgr`) and calls
      // `dm_check`.
      let caller_c_va = TEXT_BASE + 0x240;
      let mut caller_c_code = Vec::new();
      push_call_flag(&mut caller_c_code, caller_c_va, dm_check);
      push_call_ptr(&mut caller_c_code, caller_c_va, get_mgr);
      caller_c_code.extend_from_slice(&lea_rax(caller_c_va + caller_c_code.len(), vtable_va));
      caller_c_code.push(0xC3);
      partial.put_func(0x240, 0xA0, &caller_c_code);

      // `outer_c` is an unrelated grand-caller of `caller_c` that calls
      // `gc_helper` (must not hijack Pass 1 or Pass 3!).
      let mut outer_c = Vec::new();
      outer_c.extend_from_slice(&call_rel(TEXT_BASE + 0x300, caller_c_va));
      push_call_flag(&mut outer_c, TEXT_BASE + 0x300, gc_helper);
      outer_c.push(0xC3);
      partial.put_func(0x300, 0x30, &outer_c);
      // Give `gc_helper` an external caller so Pass 1 does not pick it up.
      let mut ext = Vec::new();
      push_call_flag(&mut ext, TEXT_BASE + 0x340, gc_helper);
      ext.push(0xC3);
      partial.put_func(0x340, 0x20, &ext);

      let partial_img = partial.build_pe(0x1000);
      let partial_ix = Index::new(&partial_img, Isa::X86_64 { win64: true });
      assert_eq!(dm_idle(&partial_ix), Ok(dm_check));

      // Case B: Out-of-line `Box::pin::<F>` stub (`<= MAX_BOXER_SIZE`) called
      // by `CallIdleManager::start`.
      let mut boxed = SyntheticImage::new();
      let disc_str = boxed.put_bytes(0x00, b"call_idle_disconnect");
      let dm_check = boxed.put_func(0x00, 0x20, &[0xC3]);
      let get_mgr = boxed.put_func(0x20, 0x20, &[0xC3]);

      let disc_va = TEXT_BASE + 0x60;
      let mut disc_code = Vec::new();
      push_call_flag(&mut disc_code, disc_va, dm_check);
      push_call_ptr(&mut disc_code, disc_va, get_mgr);
      disc_code.extend_from_slice(&lea_rax(disc_va + disc_code.len(), disc_str));
      disc_code.push(0xC3);
      boxed.put_func(0x60, 0x60, &disc_code);

      let vtable_va = boxed.put_vtable(0x100, 0, 0x38, 8, disc_va);

      // Small `Box::pin::<F>` stub (0x20 bytes) loads `vtable_va`.
      let box_va = TEXT_BASE + 0x100;
      let mut box_code = Vec::new();
      box_code.extend_from_slice(&lea_rax(box_va, vtable_va));
      box_code.push(0xC3);
      boxed.put_func(0x100, 0x20, &box_code);

      // `CallIdleManager::start` calls `get_mgr` and `box_pin`.
      let start_va = TEXT_BASE + 0x140;
      let mut start_code = Vec::new();
      push_call_ptr(&mut start_code, start_va, get_mgr);
      start_code.extend_from_slice(&call_rel(start_va + start_code.len(), box_va));
      start_code.push(0xC3);
      boxed.put_func(0x140, 0xA0, &start_code);

      // `caller_a` and `caller_b` call `dm_check` and `start`.
      for off in [0x200, 0x240] {
         let va = TEXT_BASE + off;
         let mut code = Vec::new();
         push_call_flag(&mut code, va, dm_check);
         code.extend_from_slice(&call_rel(va + code.len(), start_va));
         code.push(0xC3);
         boxed.put_func(off, 0x30, &code);
      }

      let boxed_img = boxed.build_pe(0x1000);
      let boxed_ix = Index::new(&boxed_img, Isa::X86_64 { win64: true });
      assert_eq!(dm_idle(&boxed_ix), Ok(dm_check));
   }

   #[test]
   fn dm_idle_fails_when_missing_ambiguous_or_non_x86_64() {
      // Missing literal.
      let mut empty = SyntheticImage::new();
      empty.put_func(0x00, 0x20, &[0xC3]);
      let image = empty.build_pe(0x1000);
      let ix = Index::new(&image, Isa::X86_64 { win64: true });
      let err = dm_idle(&ix).expect_err("must fail when call_idle_disconnect is absent");
      assert!(
         err.contains("call_idle_disconnect matched 0 times"),
         "unexpected error: {err}"
      );

      // Non-x86-64 ISA rejected when `dm_idle`/`guild_afk` are called directly.
      let arm_ix = Index::new(&image, Isa::Aarch64);
      assert!(
         dm_idle(&arm_ix)
            .expect_err("must reject arm64")
            .contains("x86-64 only")
      );
      assert!(
         guild_afk(&arm_ix)
            .expect_err("must reject arm64")
            .contains("x86-64 only")
      );

      // Missing spawner for `call_idle_disconnect`.
      let mut no_spawner = SyntheticImage::new();
      let disc_str = no_spawner.put_bytes(0x00, b"call_idle_disconnect");
      let mut disc_code = Vec::new();
      disc_code.extend_from_slice(&lea_rax(TEXT_BASE, disc_str));
      disc_code.push(0xC3);
      no_spawner.put_func(0x00, 0x20, &disc_code);
      let no_spawner_img = no_spawner.build_pe(0x1000);
      let no_spawner_ix = Index::new(&no_spawner_img, Isa::X86_64 { win64: true });
      assert!(
         dm_idle(&no_spawner_ix)
            .expect_err("must fail with no spawner")
            .contains("no spawner found")
      );

      // Two ambiguous flag-returning callees.
      let mut amb = SyntheticImage::new();
      let disc_str = amb.put_bytes(0x00, b"call_idle_disconnect");
      let check_a = amb.put_func(0x00, 0x20, &[0xC3]);
      let check_b = amb.put_func(0x20, 0x20, &[0xC3]);
      let disc_off = 0x40;
      let disc_va = TEXT_BASE + disc_off;
      let mut disc_code = Vec::new();
      push_call_flag(&mut disc_code, disc_va, check_a);
      push_call_flag(&mut disc_code, disc_va, check_b);
      disc_code.extend_from_slice(&lea_rax(disc_va + disc_code.len(), disc_str));
      disc_code.push(0xC3);
      amb.put_func(disc_off, 0x50, &disc_code);

      let vtable_va = amb.put_vtable(0x100, 0, 0x38, 8, disc_va);

      let start_off = 0x100;
      let start_va = TEXT_BASE + start_off;
      let mut start_code = Vec::new();
      start_code.extend_from_slice(&lea_rax(start_va, vtable_va));
      start_code.push(0xC3);
      amb.put_func(start_off, 0xA0, &start_code);

      let caller_off = 0x1C0;
      let caller_va = TEXT_BASE + caller_off;
      let mut caller_code = Vec::new();
      push_call_flag(&mut caller_code, caller_va, check_a);
      push_call_flag(&mut caller_code, caller_va, check_b);
      caller_code.extend_from_slice(&call_rel(caller_va + caller_code.len(), start_va));
      caller_code.push(0xC3);
      amb.put_func(caller_off, 0x40, &caller_code);

      let amb_image = amb.build_pe(0x1000);
      let amb_ix = Index::new(&amb_image, Isa::X86_64 { win64: true });
      let err = dm_idle(&amb_ix).expect_err("must fail on 2 ambiguous callees");
      assert!(err.contains("matched 2 times"), "unexpected error: {err}");
   }

   #[test]
   fn elf_sysv_got_vtable_union_direct_poll_and_vtable_validation() {
      // Genuine Linux ELF SysV image (`eh_frame_hdr`, `pdata: None`,
      // `Isa::X86_64 { win64: false }`) covering:
      // - simultaneous direct `lea` AND `.got` (`mov rax, [rip+got]`) vtable
      //   loaders (both must be unioned by `future_spawners`),
      // - `.got` tail jump (`jmp [rip+got]`) and `call [rip+got]`,
      // - 0-caller spawner branch,
      // - direct `call_sites(poll_fn)` spawner,
      // - vtable validation rejections (non-code drop_fn, size > MAX,
      //   align == 0, non-pow2 align, align > MAX, !size.is_multiple_of(align),
      //   and slot near rdata start with `slot < 3 * width`).
      let mut elf = SyntheticImage::new();
      let disc_str = elf.put_bytes(0x40, b"call_idle_disconnect");
      let target = b"libdiscord_ops_voice::guild_afk_timeout";
      let target_va = elf.put_bytes(0x60, target);
      let move_str = elf.put_bytes(0xA0, b"afk move");
      let afk_disc_str = elf.put_bytes(0xC0, b"afk disconnect");

      let cs_move = elf.put_tracing_callsite(0x100, 0x180, target_va, target.len());
      let cs_disc = elf.put_tracing_callsite(0x200, 0x280, target_va, target.len());

      let dm_check = elf.put_func(0x00, 0x20, &[0xC3]);
      let drop_fn = elf.put_func(0x20, 0x20, &[0xC3]);

      let disc_va = TEXT_BASE + 0x40;
      let mut disc_code = Vec::new();
      push_call_flag(&mut disc_code, disc_va, dm_check);
      disc_code.extend_from_slice(&lea_rax(disc_va + disc_code.len(), disc_str));
      disc_code.push(0xC3);
      elf.put_func(0x40, 0x40, &disc_code);

      // Valid 4-word vtable for `disconnect`.
      let vtable_va = elf.put_vtable(0x300, drop_fn, 0x38, 8, disc_va);
      // `.got` slot holding `vtable_va` (ELF multi-CGU PIC access).
      let vtable_got = elf.put_u64(0x340, vtable_va as u64);

      // Invalid vtable decoys pointing at `disc_va` (every one must be
      // rejected by `is_future_vtable`):
      // 1) `slot < 3 * width` (at rdata offset 0x08 -> slot - 24 underflows
      //    segment data).
      elf.put_u64(0x08, disc_va as u64);
      // 2) non-code `drop_fn` (points into `.rdata`).
      let bad_drop_vt = elf.put_vtable(0x380, RDATA_BASE + 0x40, 0x38, 8, disc_va);
      // 3) `size > MAX_FUTURE_SIZE`.
      let bad_size_vt = elf.put_vtable(0x3A0, 0, MAX_FUTURE_SIZE + 8, 8, disc_va);
      // 4) `align == 0`.
      let bad_align0_vt = elf.put_vtable(0x3C0, 0, 0x38, 0, disc_va);
      // 5) non-power-of-two `align == 6`.
      let bad_align6_vt = elf.put_vtable(0x3E0, 0, 0x36, 6, disc_va);
      // 6) `align > MAX_FUTURE_ALIGN` (`128`).
      let bad_align128_vt = elf.put_vtable(0x400, 0, 0x80, 128, disc_va);
      // 7) `!size.is_multiple_of(align)` (`size = 0x3A, align = 8`).
      let bad_rem_vt = elf.put_vtable(0x420, 0, 0x3A, 8, disc_va);

      // Fake loader loading all 6 bad vtables (must NOT enter `spawners`).
      let fake_loader_va = TEXT_BASE + 0x100;
      let mut fake_code = Vec::new();
      for vt in [
         bad_drop_vt,
         bad_size_vt,
         bad_align0_vt,
         bad_align6_vt,
         bad_align128_vt,
         bad_rem_vt,
      ] {
         fake_code.extend_from_slice(&lea_rax(fake_loader_va + fake_code.len(), vt));
      }
      fake_code.push(0xC3);
      elf.put_func(0x100, 0x40, &fake_code);

      // Spawner 1: 0-caller spawner that loads `vtable_va` directly via `lea`
      // AND calls `dm_check` (exercises direct vtable load + 0-caller spawner).
      let spawner_direct_va = TEXT_BASE + 0x180;
      let mut spawner_direct_code = Vec::new();
      push_call_flag(&mut spawner_direct_code, spawner_direct_va, dm_check);
      spawner_direct_code.extend_from_slice(&lea_rax(
         spawner_direct_va + spawner_direct_code.len(),
         vtable_va,
      ));
      spawner_direct_code.push(0xC3);
      elf.put_func(0x180, 0xA0, &spawner_direct_code);

      // Spawner 2: loads `vtable_va` via `.got` (`mov rax, [rip + vtable_got]`),
      // called via `.got` tail jump (`jmp [rip + got]`) by `caller_got` which
      // also calls `dm_check`. Under the old `if loaders.is_empty()` bug,
      // `spawner_got` was skipped so `caller_got` stayed outside `entry_points`
      // and `dm_idle` failed!
      let spawner_got_va = TEXT_BASE + 0x240;
      let mut spawner_got_code = Vec::new();
      spawner_got_code.extend_from_slice(&mov_rax_rip(spawner_got_va, vtable_got));
      spawner_got_code.push(0xC3);
      elf.put_func(0x240, 0xA0, &spawner_got_code);

      let spawner_got_slot = elf.put_u64(0x460, spawner_got_va as u64);
      let caller_got_va = TEXT_BASE + 0x300;
      let mut caller_got_code = Vec::new();
      push_call_flag(&mut caller_got_code, caller_got_va, dm_check);
      caller_got_code.extend_from_slice(&jmp_got(
         caller_got_va + caller_got_code.len(),
         spawner_got_slot,
      ));
      elf.put_func(0x300, 0x30, &caller_got_code);

      // Guild AFK callbacks on ELF, called via `.got` `call` and `.got` `jmp`.
      let afk_move = emit_callback(&mut elf, 0x340, cs_move, move_str);
      let afk_disc = emit_callback(&mut elf, 0x380, cs_disc, afk_disc_str);
      let move_got = elf.put_u64(0x470, afk_move as u64);
      let disc_got = elf.put_u64(0x478, afk_disc as u64);

      let mut elf_afk_caller = Vec::new();
      elf_afk_caller.extend_from_slice(&call_got(TEXT_BASE + 0x3C0, move_got));
      elf_afk_caller.extend_from_slice(&jmp_got(
         TEXT_BASE + 0x3C0 + elf_afk_caller.len(),
         disc_got,
      ));
      elf.put_func(0x3C0, 0x20, &elf_afk_caller);

      let image = elf.build_elf(0x600);
      assert!(image.pdata.is_none());
      assert!(image.eh_frame_hdr.is_some());
      let ix = Index::new(&image, Isa::X86_64 { win64: false });

      // Verify `future_spawners` found both direct and GOT loaders and excluded
      // the invalid-vtable `fake_loader`.
      let spawners = future_spawners(&ix, disc_va);
      let spawner_starts: Vec<usize> = spawners.iter().map(|func| func.start).collect();
      assert_eq!(spawner_starts, vec![spawner_direct_va, spawner_got_va]);

      let all = call_idle(&ix).expect("ELF SysV call_idle should succeed");
      assert_eq!(all.dm_idle, dm_check);
      assert_eq!(all.afk_move, afk_move);
      assert_eq!(all.afk_disconnect, afk_disc);
   }

   #[test]
   fn elf_sysv_direct_poll_callsite_spawner() {
      // Direct `call_sites(poll_fn)` spawner (no vtable at all) on genuine
      // Linux ELF SysV (`eh_frame_hdr`, `win64: false`).
      let mut direct_elf = SyntheticImage::new();
      let disc_str = direct_elf.put_bytes(0x00, b"call_idle_disconnect");
      let dm_check = direct_elf.put_func(0x00, 0x20, &[0xC3]);

      let disc_va = TEXT_BASE + 0x40;
      let mut disc_code = Vec::new();
      push_call_flag(&mut disc_code, disc_va, dm_check);
      disc_code.extend_from_slice(&lea_rax(disc_va + disc_code.len(), disc_str));
      disc_code.push(0xC3);
      direct_elf.put_func(0x40, 0x40, &disc_code);

      // Wrapper directly calls `disconnect` (`call_sites(poll_fn)`).
      let poller_va = TEXT_BASE + 0xA0;
      let mut poller_code = Vec::new();
      poller_code.extend_from_slice(&call_rel(poller_va, disc_va));
      poller_code.push(0xC3);
      direct_elf.put_func(0xA0, 0xA0, &poller_code);

      let entry_va = TEXT_BASE + 0x160;
      let mut entry_code = Vec::new();
      push_call_flag(&mut entry_code, entry_va, dm_check);
      entry_code.extend_from_slice(&call_rel(entry_va + entry_code.len(), poller_va));
      entry_code.push(0xC3);
      direct_elf.put_func(0x160, 0x30, &entry_code);

      let direct_img = direct_elf.build_elf(0x400);
      let direct_ix = Index::new(&direct_img, Isa::X86_64 { win64: false });
      assert_eq!(dm_idle(&direct_ix), Ok(dm_check));
   }

   #[test]
   fn call_idle_rejects_cross_collision_and_locator_reports_independent_halves() {
      let target = b"libdiscord_ops_voice::guild_afk_timeout";

      // Case A: `dm_idle == afk_move` collision rejected by `call_idle()` and
      // by `LOCATORS` `"call idle"`.
      let mut col = SyntheticImage::new();
      let disc_str = col.put_bytes(0x00, b"call_idle_disconnect");
      let target_va = col.put_bytes(0x40, target);
      let move_str = col.put_bytes(0x80, b"afk move");
      let afk_disc_str = col.put_bytes(0xA0, b"afk disconnect");
      let cs_move = col.put_tracing_callsite(0x100, 0x180, target_va, target.len());
      let cs_disc = col.put_tracing_callsite(0x200, 0x280, target_va, target.len());

      // `shared_fn` is BOTH `dm_idle` and `afk_move`!
      let shared_fn = emit_callback(&mut col, 0x00, cs_move, move_str);
      let afk_disc = emit_callback(&mut col, 0x40, cs_disc, afk_disc_str);

      let disc_va = TEXT_BASE + 0x80;
      let mut disc_code = Vec::new();
      push_call_flag(&mut disc_code, disc_va, shared_fn);
      disc_code.extend_from_slice(&lea_rax(disc_va + disc_code.len(), disc_str));
      disc_code.push(0xC3);
      col.put_func(0x80, 0x40, &disc_code);

      let vtable_va = col.put_vtable(0x300, 0, 0x38, 8, disc_va);

      let start_va = TEXT_BASE + 0x100;
      let mut start_code = Vec::new();
      start_code.extend_from_slice(&lea_rax(start_va, vtable_va));
      start_code.push(0xC3);
      col.put_func(0x100, 0xA0, &start_code);

      let caller_va = TEXT_BASE + 0x1C0;
      let mut caller_code = Vec::new();
      push_call_flag(&mut caller_code, caller_va, shared_fn);
      caller_code.extend_from_slice(&call_rel(caller_va + caller_code.len(), start_va));
      caller_code.extend_from_slice(&call_rel(caller_va + caller_code.len(), afk_disc));
      caller_code.push(0xC3);
      col.put_func(0x1C0, 0x40, &caller_code);

      let col_img = col.build_pe(0x1000);
      let col_ix = Index::new(&col_img, Isa::X86_64 { win64: true });
      let err = call_idle(&col_ix).expect_err("dm_idle == afk_move must fail");
      assert!(err.contains("collides"), "unexpected error: {err}");

      let locator = crate::locate::LOCATORS
         .iter()
         .find(|loc| loc.name == "call idle")
         .expect("call idle locator registered");
      let loc_err = (locator.run)(&col_ix).expect_err("locator must reject collision");
      assert!(loc_err.contains("collides"), "unexpected error: {loc_err}");

      // Case B: `LOCATORS` `"call idle"` returns `"x86-64 only"` on arm64.
      let arm_ix = Index::new(&col_img, Isa::Aarch64);
      assert_eq!((locator.run)(&arm_ix).as_deref(), Ok("x86-64 only"));

      // Case C: `dm_idle` fails while `guild_afk` succeeds -> locator surfaces
      // `(guild_afk ok)` instead of short-circuiting.
      let mut half = SyntheticImage::new();
      let target_va = half.put_bytes(0x00, target);
      let move_str = half.put_bytes(0x40, b"afk move");
      let afk_disc_str = half.put_bytes(0x60, b"afk disconnect");
      let cs_move = half.put_tracing_callsite(0x100, 0x180, target_va, target.len());
      let cs_disc = half.put_tracing_callsite(0x200, 0x280, target_va, target.len());

      let afk_move = emit_callback(&mut half, 0x00, cs_move, move_str);
      let afk_disc = emit_callback(&mut half, 0x40, cs_disc, afk_disc_str);
      let mut caller = Vec::new();
      caller.extend_from_slice(&call_rel(TEXT_BASE + 0x80, afk_move));
      caller.extend_from_slice(&call_rel(TEXT_BASE + 0x80 + caller.len(), afk_disc));
      caller.push(0xC3);
      half.put_func(0x80, 0x20, &caller);

      let half_img = half.build_pe(0x1000);
      let half_ix = Index::new(&half_img, Isa::X86_64 { win64: true });
      let half_err = (locator.run)(&half_ix).expect_err("missing dm_idle must fail");
      assert!(
         half_err.contains("dm:") && half_err.contains("(guild_afk ok)"),
         "unexpected error: {half_err}"
      );

      // Case D: both halves fail -> locator reports both.
      let mut empty = SyntheticImage::new();
      empty.put_func(0x00, 0x20, &[0xC3]);
      let empty_img = empty.build_pe(0x1000);
      let empty_ix = Index::new(&empty_img, Isa::X86_64 { win64: true });
      let both_err = (locator.run)(&empty_ix).expect_err("empty image must fail");
      assert!(
         both_err.contains("dm:") && both_err.contains("guild_afk:"),
         "unexpected error: {both_err}"
      );
   }

   #[test]
   fn callsite_guard_checks_backward_jne_distinct_callers_and_cmp_rax_1() {
      // Case A: backward `jne` into an earlier block inside the same caller
      // (`caller.start <= target < site`) that dereferences `[rax + 8]` must
      // reject the nullable-pointer candidate.
      let mut back = SyntheticImage::new();
      let disc_str = back.put_bytes(0x00, b"call_idle_disconnect");
      let opt_ref = back.put_func(0x00, 0x20, &[0xC3]);

      // `disconnect`: `jmp +5` (skip earlier deref block), block at +2:
      // `mov rcx, [rax + 8]; ret`, then at +7: `call opt_ref; test rax, rax;
      // jne -15 (back to +2); lea rax, [disc_str]; ret`.
      let disc_va = TEXT_BASE + 0x40;
      let mut disc_code = Vec::new();
      disc_code.extend_from_slice(&[0xEB, 0x05]); // jmp +7
      let deref_off = disc_code.len(); // 2
      disc_code.extend_from_slice(&[0x48, 0x8B, 0x48, 0x08, 0xC3]); // mov rcx, [rax+8]; ret
      disc_code.extend_from_slice(&call_rel(disc_va + disc_code.len(), opt_ref));
      disc_code.extend_from_slice(&[0x48, 0x85, 0xC0]); // test rax, rax
      let jne_next = disc_code.len() + 2;
      let rel = i8::try_from(deref_off.cast_signed() - jne_next.cast_signed()).expect("rel8");
      disc_code.extend_from_slice(&[0x75, rel.cast_unsigned()]); // jne deref_off
      disc_code.extend_from_slice(&lea_rax(disc_va + disc_code.len(), disc_str));
      disc_code.push(0xC3);
      back.put_func(0x40, 0x40, &disc_code);

      let vtable_va = back.put_vtable(0x100, 0, 0x38, 8, disc_va);
      let start_va = TEXT_BASE + 0xA0;
      let mut start_code = Vec::new();
      start_code.extend_from_slice(&lea_rax(start_va, vtable_va));
      start_code.push(0xC3);
      back.put_func(0xA0, 0xA0, &start_code);

      let caller_va = TEXT_BASE + 0x160;
      let mut caller_code = Vec::new();
      push_call_flag(&mut caller_code, caller_va, opt_ref);
      caller_code.extend_from_slice(&call_rel(caller_va + caller_code.len(), start_va));
      caller_code.push(0xC3);
      back.put_func(0x160, 0x30, &caller_code);

      let back_img = back.build_pe(0x1000);
      let back_ix = Index::new(&back_img, Isa::X86_64 { win64: true });
      assert!(
         dm_idle(&back_ix)
            .expect_err("backward jne deref must be rejected")
            .contains("matched 0 times")
      );

      // Case B: two flag-testing call sites inside `disconnect` alone plus a
      // void-epilogue `Forwards` caller (`call target; ret`) must NOT satisfy
      // the distinct-callers requirement.
      let mut dup_disc = SyntheticImage::new();
      let disc_str = dup_disc.put_bytes(0x00, b"call_idle_disconnect");
      let helper = dup_disc.put_func(0x00, 0x20, &[0xC3]);

      let disc_va = TEXT_BASE + 0x40;
      let mut disc_code = Vec::new();
      push_call_flag(&mut disc_code, disc_va, helper);
      push_call_flag(&mut disc_code, disc_va, helper);
      disc_code.extend_from_slice(&lea_rax(disc_va + disc_code.len(), disc_str));
      disc_code.push(0xC3);
      dup_disc.put_func(0x40, 0x50, &disc_code);

      let vtable_va = dup_disc.put_vtable(0x100, 0, 0x38, 8, disc_va);
      let start_va = TEXT_BASE + 0xA0;
      let mut start_code = Vec::new();
      start_code.extend_from_slice(&lea_rax(start_va, vtable_va));
      start_code.push(0xC3);
      dup_disc.put_func(0xA0, 0xA0, &start_code);

      // Caller calls `start`, then `call helper; ret` (void epilogue /
      // `Forwards` without testing any flag).
      let caller_va = TEXT_BASE + 0x160;
      let mut caller_code = Vec::new();
      caller_code.extend_from_slice(&call_rel(caller_va, start_va));
      caller_code.extend_from_slice(&call_rel(caller_va + caller_code.len(), helper));
      caller_code.push(0xC3);
      dup_disc.put_func(0x160, 0x30, &caller_code);

      let dup_img = dup_disc.build_pe(0x1000);
      let dup_ix = Index::new(&dup_img, Isa::X86_64 { win64: true });
      assert!(
         dm_idle(&dup_ix)
            .expect_err("must require a distinct non-disconnect flag-testing caller")
            .contains("matched 0 times")
      );

      // Case C: `cmp rax, 1; je ...` (discriminant == 1) does NOT invert the
      // null-pointer dereference heuristic even if the fallthrough (`!= 1`)
      // happens to reuse `rax` or another register.
      let mut cmp1 = SyntheticImage::new();
      let disc_str = cmp1.put_bytes(0x00, b"call_idle_disconnect");
      let dm_check = cmp1.put_func(0x00, 0x20, &[0xC3]);

      let disc_va = TEXT_BASE + 0x40;
      let mut disc_code = Vec::new();
      disc_code.extend_from_slice(&call_rel(disc_va, dm_check));
      // `cmp rax, 1; je +4; mov rcx, [rax + 8]` (not a null-pointer test!).
      disc_code.extend_from_slice(&[0x48, 0x83, 0xF8, 0x01, 0x74, 0x04, 0x48, 0x8B, 0x48, 0x08]);
      disc_code.extend_from_slice(&lea_rax(disc_va + disc_code.len(), disc_str));
      disc_code.push(0xC3);
      cmp1.put_func(0x40, 0x40, &disc_code);

      let vtable_va = cmp1.put_vtable(0x100, 0, 0x38, 8, disc_va);
      let start_va = TEXT_BASE + 0xA0;
      let mut start_code = Vec::new();
      start_code.extend_from_slice(&lea_rax(start_va, vtable_va));
      start_code.push(0xC3);
      cmp1.put_func(0xA0, 0xA0, &start_code);

      let caller_va = TEXT_BASE + 0x160;
      let mut caller_code = Vec::new();
      caller_code.extend_from_slice(&call_rel(caller_va, dm_check));
      caller_code.extend_from_slice(&[0x48, 0x83, 0xF8, 0x01, 0x75, 0x00]); // cmp rax, 1; jne +0
      caller_code.extend_from_slice(&call_rel(caller_va + caller_code.len(), start_va));
      caller_code.push(0xC3);
      cmp1.put_func(0x160, 0x30, &caller_code);

      let cmp1_img = cmp1.build_pe(0x1000);
      let cmp1_ix = Index::new(&cmp1_img, Isa::X86_64 { win64: true });
      assert_eq!(dm_idle(&cmp1_ix), Ok(dm_check));
   }
}
