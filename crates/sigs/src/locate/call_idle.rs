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

use crate::{
   Found,
   index::{
      Func,
      Funcs,
      Index,
   },
   one,
};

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

/// Locates the DM call idle check and both guild AFK voice timeout callbacks.
pub fn call_idle(ix: &Index<'_>) -> Found<CallIdle> {
   let dm = dm_idle(ix)?;
   let afk = guild_afk(ix)?;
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
/// `dm_idle` is therefore the unique callee of `call_idle_disconnect` with at
/// least two callers whose callers all lie inside `{call_idle_disconnect}`
/// union the callers of `CallIdleManager::start` (tolerating individual callers
/// inlining `dm_idle`, with a fallback including the spawners themselves if
/// `CallIdleManager::start` was inlined into its callers).
pub fn dm_idle(ix: &Index<'_>) -> Found<usize> {
   let disconnect = ix
      .literal(b"call_idle_disconnect")
      .one("call_idle_disconnect")?;
   let spawners = future_spawners(ix, disconnect.start);
   if spawners.is_empty() {
      return Err("no spawner found for call_idle_disconnect future".to_owned());
   }

   let mut entry_points = HashSet::from([disconnect.start]);
   for spawner in &spawners {
      let callers = spawner.callers();
      if callers.is_empty() {
         entry_points.insert(spawner.start);
      } else {
         entry_points.extend(callers.iter().map(|func| func.start));
      }
   }

   let mut candidates = exclusive_callees(ix, disconnect, &entry_points);
   if candidates.is_empty() {
      entry_points.extend(spawners.iter().map(|func| func.start));
      candidates = exclusive_callees(ix, disconnect, &entry_points);
   }
   one("DM call idle check", &candidates)
}

/// Locates both `guild_afk_timeout` callbacks (`"afk move"` and
/// `"afk disconnect"`), scanning tracing metadata once.
pub fn guild_afk(ix: &Index<'_>) -> Found<GuildAfk> {
   let traced = ix.tracing("libdiscord_ops_voice::guild_afk_timeout");
   if traced.is_empty() {
      return Err("no libdiscord_ops_voice::guild_afk_timeout tracing callsite found".to_owned());
   }
   Ok(GuildAfk {
      move_cb:    guild_afk_callback(ix, &traced, b"afk move", "guild AFK move")?,
      disconnect: guild_afk_callback(ix, &traced, b"afk disconnect", "guild AFK disconnect")?,
   })
}

/// Functions that construct a `dyn Future` whose `poll` is `poll_fn` (loading
/// its 4-word vtable `[drop_in_place, size, align, poll]`), plus any direct
/// callers of `poll_fn`.
fn future_spawners<'ix>(ix: &'ix Index<'ix>, poll_fn: usize) -> Vec<Func<'ix>> {
   const MAX_FUTURE_SIZE: usize = 0x1_0000;
   const MAX_FUTURE_ALIGN: usize = 64;

   let width = ix.image.pointer_width;
   let mut starts = Vec::new();
   for slot in ix.image.pointers_to(poll_fn) {
      let Some(vtable) = slot.checked_sub(3 * width) else {
         continue;
      };
      let (Some(drop_fn), Some(size), Some(align)) = (
         ix.image.read_usize(vtable),
         ix.image.read_usize(vtable + width),
         ix.image.read_usize(vtable + 2 * width),
      ) else {
         continue;
      };
      let valid_drop = drop_fn == 0 || ix.image.is_code(drop_fn);
      let valid_layout =
         size <= MAX_FUTURE_SIZE && align.is_power_of_two() && align <= MAX_FUTURE_ALIGN;
      if !valid_drop || !valid_layout {
         continue;
      }
      let loaders = ix.loaders(vtable..vtable + 1);
      if loaders.is_empty() {
         for got in ix.image.pointers_to(vtable) {
            starts.extend(ix.loaders(got..got + 1).iter().map(|func| func.start));
         }
      } else {
         starts.extend(loaders.iter().map(|func| func.start));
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

/// Distinct callees of `disconnect` called at least twice and exclusively by
/// functions in `entry_points`.
fn exclusive_callees(
   ix: &Index<'_>,
   disconnect: Func<'_>,
   entry_points: &HashSet<usize>,
) -> Vec<usize> {
   let mut callees = disconnect.calls();
   callees.sort_unstable();
   callees.dedup();
   callees
      .into_iter()
      .filter(|&callee| {
         let Ok(func) = ix.func(callee) else {
            return false;
         };
         let callers = func.callers();
         callers.len() >= 2
            && callers
               .iter()
               .all(|caller| entry_points.contains(&caller.start))
      })
      .collect()
}

/// A `libdiscord_ops_voice::guild_afk_timeout` tracing function that also
/// loads `marker` (`"afk move"` or `"afk disconnect"`) and has at least one
/// direct or GOT caller (rejecting a vtable-only `Future::poll` if LLVM
/// inlines the single-caller callback into its enclosing timer future).
fn guild_afk_callback(
   ix: &Index<'_>,
   traced: &Funcs<'_>,
   marker: &[u8],
   what: &str,
) -> Found<usize> {
   let candidates = ix.literal(marker).and(traced);
   let had_candidates = !candidates.is_empty();
   let called = candidates.filter(|func| !func.callers().is_empty());
   if had_candidates && called.is_empty() {
      return Err(format!(
         "{what} has no direct callers (likely inlined into Future::poll)"
      ));
   }
   called.one(what).map(|func| func.start)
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

   const TEXT_BASE: usize = 0x1000_0000;
   const RDATA_BASE: usize = 0x1001_0000;

   struct SyntheticImage {
      text:  Vec<u8>,
      rdata: Vec<u8>,
      pdata: Vec<(u32, u32)>,
   }

   impl SyntheticImage {
      fn new() -> Self {
         Self {
            text:  vec![0x90; 0x800],
            rdata: vec![0; 0x1000],
            pdata: Vec::new(),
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

      fn put_func(&mut self, text_off: usize, len: usize, code: &[u8]) -> usize {
         assert!(code.len() <= len);
         self.text[text_off..text_off + code.len()].copy_from_slice(code);
         let start = u32::try_from(text_off).expect("text_off fits u32");
         let end = u32::try_from(text_off + len).expect("text_end fits u32");
         self.pdata.push((start, end));
         TEXT_BASE + text_off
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

      fn build(&mut self, pdata_off: usize) -> Image<'_> {
         self.pdata.sort_unstable();
         let mut len = 0;
         for &(start, end) in &self.pdata {
            let at = pdata_off + len;
            self.rdata[at..at + 4].copy_from_slice(&start.to_le_bytes());
            self.rdata[at + 4..at + 8].copy_from_slice(&end.to_le_bytes());
            self.rdata[at + 8..at + 12].copy_from_slice(&0u32.to_le_bytes());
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
            pdata:           Some((TEXT_BASE, RDATA_BASE + pdata_off, len)),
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

   fn emit_callback(
      img: &mut SyntheticImage,
      text_off: usize,
      callsite_va: usize,
      marker_va: usize,
   ) -> usize {
      let va = TEXT_BASE + text_off;
      let mut code = Vec::new();
      code.extend_from_slice(&lea_rax(va, callsite_va));
      code.extend_from_slice(&lea_rax(va + code.len(), marker_va));
      code.push(0xC3);
      img.put_func(text_off, 0x20, &code)
   }

   #[test]
   fn guild_afk_accepts_direct_and_got_called_helpers() {
      let mut synth = SyntheticImage::new();
      let target = b"libdiscord_ops_voice::guild_afk_timeout";
      let target_va = synth.put_bytes(0x00, target);
      let move_str = synth.put_bytes(0x40, b"afk move");
      let disc_str = synth.put_bytes(0x60, b"afk disconnect");

      let cs_move = synth.put_tracing_callsite(0x100, 0x180, target_va, target.len());
      let cs_disc = synth.put_tracing_callsite(0x200, 0x280, target_va, target.len());

      let afk_move = emit_callback(&mut synth, 0x00, cs_move, move_str);
      let afk_disc = emit_callback(&mut synth, 0x40, cs_disc, disc_str);

      // Direct caller for afk_move.
      let mut poll_move = Vec::new();
      poll_move.extend_from_slice(&call_rel(TEXT_BASE + 0x80, afk_move));
      poll_move.push(0xC3);
      synth.put_func(0x80, 0x20, &poll_move);

      // GOT-indirect caller for afk_disconnect (Linux ELF `.got` pattern).
      let got_slot = synth.put_u64(0x300, afk_disc as u64);
      let mut poll_disc = Vec::new();
      poll_disc.extend_from_slice(&call_got(TEXT_BASE + 0xC0, got_slot));
      poll_disc.push(0xC3);
      synth.put_func(0xC0, 0x20, &poll_disc);

      let image = synth.build(0x800);
      let ix = Index::new(&image, Isa::X86_64 { win64: true });
      let found = guild_afk(&ix).expect("should locate both guild AFK callbacks");
      assert_eq!(found.move_cb, afk_move);
      assert_eq!(found.disconnect, afk_disc);
   }

   #[test]
   fn guild_afk_rejects_vtable_only_future_poll() {
      let mut synth = SyntheticImage::new();
      let target = b"libdiscord_ops_voice::guild_afk_timeout";
      let target_va = synth.put_bytes(0x00, target);
      let move_str = synth.put_bytes(0x40, b"afk move");
      let disc_str = synth.put_bytes(0x60, b"afk disconnect");

      let cs_move = synth.put_tracing_callsite(0x100, 0x180, target_va, target.len());
      let cs_disc = synth.put_tracing_callsite(0x200, 0x280, target_va, target.len());

      // Simulate `afk_move` inlined into a vtable-only `Future::poll` (0 direct
      // callers, referenced only from a `.rdata` vtable).
      let inlined_poll = emit_callback(&mut synth, 0x00, cs_move, move_str);
      synth.put_u64(0x300, 0);
      synth.put_u64(0x308, 0x38);
      synth.put_u64(0x310, 8);
      synth.put_u64(0x318, inlined_poll as u64);

      let afk_disc = emit_callback(&mut synth, 0x40, cs_disc, disc_str);
      let mut poll_disc = Vec::new();
      poll_disc.extend_from_slice(&call_rel(TEXT_BASE + 0x80, afk_disc));
      poll_disc.push(0xC3);
      synth.put_func(0x80, 0x20, &poll_disc);

      let image = synth.build(0x800);
      let ix = Index::new(&image, Isa::X86_64 { win64: true });
      let err = guild_afk(&ix).expect_err("must reject 0-caller Future::poll");
      assert!(err.contains("no direct callers"), "unexpected error: {err}");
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

      // `disconnect` (`call_idle_disconnect` Future::poll) calls `get_mgr`,
      // `dm_check`, `local_helper` (1 caller), and `shared_helper` (called
      // outside CallIdleManager too).
      let disc_off = 0x100;
      let disc_va = TEXT_BASE + disc_off;
      let mut disc_code = Vec::new();
      disc_code.extend_from_slice(&call_rel(disc_va + disc_code.len(), get_mgr));
      disc_code.extend_from_slice(&call_rel(disc_va + disc_code.len(), dm_check));
      disc_code.extend_from_slice(&lea_rax(disc_va + disc_code.len(), disc_str));
      disc_code.extend_from_slice(&call_rel(disc_va + disc_code.len(), local_helper));
      disc_code.extend_from_slice(&call_rel(disc_va + disc_code.len(), shared_helper));
      disc_code.push(0xC3);
      synth.put_func(disc_off, 0x40, &disc_code);

      // 4-word `dyn Future` vtable for `disconnect`.
      let vtable_va = synth.put_u64(0x100, drop_future as u64);
      synth.put_u64(0x108, 0x38);
      synth.put_u64(0x110, 8);
      synth.put_u64(0x118, disc_va as u64);

      // `CallIdleManager::start` loads the vtable and calls `get_mgr`.
      let start_off = 0x160;
      let start_va = TEXT_BASE + start_off;
      let mut start_code = Vec::new();
      start_code.extend_from_slice(&call_rel(start_va + start_code.len(), get_mgr));
      start_code.extend_from_slice(&lea_rax(start_va + start_code.len(), vtable_va));
      start_code.push(0xC3);
      synth.put_func(start_off, 0x40, &start_code);

      // Three callers of `start`: `caller_a` and `caller_b` call `dm_check`;
      // `caller_c` simulates inlining `dm_check` (does NOT call `dm_check`).
      for (off, calls_check) in [(0x1C0, true), (0x200, true), (0x240, false)] {
         let va = TEXT_BASE + off;
         let mut code = Vec::new();
         if calls_check {
            code.extend_from_slice(&call_rel(va + code.len(), dm_check));
         }
         code.extend_from_slice(&call_rel(va + code.len(), start_va));
         code.push(0xC3);
         synth.put_func(off, 0x20, &code);
      }

      // Unrelated function calling `shared_helper` so it is excluded.
      let mut other = Vec::new();
      other.extend_from_slice(&call_rel(TEXT_BASE + 0x280, shared_helper));
      other.push(0xC3);
      synth.put_func(0x280, 0x20, &other);

      let image = synth.build(0x800);
      let ix = Index::new(&image, Isa::X86_64 { win64: true });
      assert_eq!(dm_idle(&ix), Ok(dm_check));
   }

   #[test]
   fn dm_idle_locates_when_start_is_inlined_into_callers() {
      let mut synth = SyntheticImage::new();
      let disc_str = synth.put_bytes(0x00, b"call_idle_disconnect");

      let dm_check = synth.put_func(0x00, 0x20, &[0xC3]);
      let disc_off = 0x40;
      let disc_va = TEXT_BASE + disc_off;
      let mut disc_code = Vec::new();
      disc_code.extend_from_slice(&call_rel(disc_va + disc_code.len(), dm_check));
      disc_code.extend_from_slice(&lea_rax(disc_va + disc_code.len(), disc_str));
      disc_code.push(0xC3);
      synth.put_func(disc_off, 0x40, &disc_code);

      let vtable_va = synth.put_u64(0x100, 0);
      synth.put_u64(0x108, 0x38);
      synth.put_u64(0x110, 8);
      synth.put_u64(0x118, disc_va as u64);

      // Both entry points inlined `CallIdleManager::start` (so they load the
      // vtable directly) AND have external callers themselves.
      let mut spawner_a = Vec::new();
      spawner_a.extend_from_slice(&call_rel(TEXT_BASE + 0x100, dm_check));
      spawner_a.extend_from_slice(&lea_rax(TEXT_BASE + 0x100 + spawner_a.len(), vtable_va));
      spawner_a.push(0xC3);
      let spawner_a_va = synth.put_func(0x100, 0x20, &spawner_a);

      let mut outer = Vec::new();
      outer.extend_from_slice(&call_rel(TEXT_BASE + 0x140, spawner_a_va));
      outer.push(0xC3);
      synth.put_func(0x140, 0x20, &outer);

      let image = synth.build(0x800);
      let ix = Index::new(&image, Isa::X86_64 { win64: true });
      assert_eq!(dm_idle(&ix), Ok(dm_check));
   }

   #[test]
   fn dm_idle_fails_when_missing_or_ambiguous() {
      let mut empty = SyntheticImage::new();
      empty.put_func(0x00, 0x20, &[0xC3]);
      let image = empty.build(0x800);
      let ix = Index::new(&image, Isa::X86_64 { win64: true });
      assert!(dm_idle(&ix).is_err());

      let mut amb = SyntheticImage::new();
      let disc_str = amb.put_bytes(0x00, b"call_idle_disconnect");
      let check_a = amb.put_func(0x00, 0x20, &[0xC3]);
      let check_b = amb.put_func(0x20, 0x20, &[0xC3]);
      let disc_off = 0x40;
      let disc_va = TEXT_BASE + disc_off;
      let mut disc_code = Vec::new();
      disc_code.extend_from_slice(&call_rel(disc_va + disc_code.len(), check_a));
      disc_code.extend_from_slice(&call_rel(disc_va + disc_code.len(), check_b));
      disc_code.extend_from_slice(&lea_rax(disc_va + disc_code.len(), disc_str));
      disc_code.push(0xC3);
      amb.put_func(disc_off, 0x40, &disc_code);

      let vtable_va = amb.put_u64(0x100, 0);
      amb.put_u64(0x108, 0x38);
      amb.put_u64(0x110, 8);
      amb.put_u64(0x118, disc_va as u64);

      let start_off = 0x100;
      let start_va = TEXT_BASE + start_off;
      let mut start_code = Vec::new();
      start_code.extend_from_slice(&lea_rax(start_va, vtable_va));
      start_code.push(0xC3);
      amb.put_func(start_off, 0x20, &start_code);

      let caller_off = 0x140;
      let caller_va = TEXT_BASE + caller_off;
      let mut caller_code = Vec::new();
      caller_code.extend_from_slice(&call_rel(caller_va + caller_code.len(), check_a));
      caller_code.extend_from_slice(&call_rel(caller_va + caller_code.len(), check_b));
      caller_code.extend_from_slice(&call_rel(caller_va + caller_code.len(), start_va));
      caller_code.push(0xC3);
      amb.put_func(caller_off, 0x40, &caller_code);

      let amb_image = amb.build(0x800);
      let amb_ix = Index::new(&amb_image, Isa::X86_64 { win64: true });
      let err = dm_idle(&amb_ix).expect_err("must fail on 2 ambiguous callees");
      assert!(err.contains("matched 2 times"), "unexpected error: {err}");
   }
}
