//! Suppresses Desktop Phoenix's DM call 3-minute idle disconnect and guild
//! voice AFK channel move / disconnect timers while a plugin holds
//! `phoenix.ui.disableCallIdle`.
//!
//! Each target is hooked with a naked tail-jump shim: when suppression is off,
//! it forwards straight to the trampoline without touching any argument
//! register or stack slot; when suppression is on, it returns early (`None` for
//! the DM solo check, `()` for both guild AFK callbacks), none of which own
//! arguments to drop.

use std::{
   str::FromStr,
   sync::atomic::{
      AtomicU8,
      AtomicUsize,
      Ordering,
   },
};

use phoenix_hook::image::Image;
use phoenix_sigs::{
   desktop::{
      self,
      HookPoint,
   },
   index::Index,
   locate::call_idle,
};

const DM_BIT: u8 = 1 << 0;
const AFK_BIT: u8 = 1 << 1;

const DM_STAY: &str = "DM call idle stays active";
const AFK_STAY: &str = "guild AFK timeouts stay active";

/// Bitmask of currently suppressed [`IdleKind`]s (`DM_BIT` | `AFK_BIT`), packed
/// into one byte so [`set_disabled`] updates both kinds atomically.
static DISABLED: AtomicU8 = AtomicU8::new(0);

static DM_IDLE: AtomicUsize = AtomicUsize::new(0);
static AFK_MOVE: AtomicUsize = AtomicUsize::new(0);
static AFK_DISCONNECT: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdleKind {
   DmCall,
   GuildAfk,
}

impl FromStr for IdleKind {
   type Err = ();

   fn from_str(name: &str) -> Result<Self, Self::Err> {
      match name {
         "dmCall" => Ok(Self::DmCall),
         "guildAfk" => Ok(Self::GuildAfk),
         _ => Err(()),
      }
   }
}

/// Pre-resolved DM call idle hook target.
pub struct DmHook {
   func:  usize,
   point: HookPoint,
}

/// Pre-resolved guild AFK move and disconnect hook targets.
pub struct GuildAfkHook {
   move_cb:          usize,
   move_point:       HookPoint,
   disconnect:       usize,
   disconnect_point: HookPoint,
}

/// Cross-validated call idle hook targets resolved before any code is patched.
pub struct Located {
   pub dm:        Result<DmHook, String>,
   pub guild_afk: Result<GuildAfkHook, String>,
}

/// Whether every hook required for `kind` installed on this build.
#[must_use]
pub fn supports(kind: IdleKind) -> bool {
   match kind {
      IdleKind::DmCall => DM_IDLE.load(Ordering::Acquire) != 0,
      IdleKind::GuildAfk => {
         AFK_MOVE.load(Ordering::Acquire) != 0 && AFK_DISCONNECT.load(Ordering::Acquire) != 0
      },
   }
}

/// Whether at least one call idle kind is hooked on this build.
#[must_use]
pub fn ready() -> bool {
   supports(IdleKind::DmCall) || supports(IdleKind::GuildAfk)
}

/// Locates, cross-validates, and resolves hook points for all three call idle
/// targets before any hook mutates `image`.
#[must_use]
pub fn locate(image: &Image<'static>, ix: &Index<'_>) -> Located {
   let (dm, afk) = validate_targets(call_idle::dm_idle(ix), call_idle::guild_afk(ix));
   let dm = dm.and_then(|func| {
      let point = desktop::hook_point(image, func).map_err(|err| format!("dm_idle: {err}"))?;
      Ok(DmHook { func, point })
   });
   let guild_afk = afk.and_then(|found| {
      let move_point =
         desktop::hook_point(image, found.move_cb).map_err(|err| format!("afk_move: {err}"))?;
      let disconnect_point = desktop::hook_point(image, found.disconnect)
         .map_err(|err| format!("afk_disconnect: {err}"))?;
      Ok(GuildAfkHook {
         move_cb: found.move_cb,
         move_point,
         disconnect: found.disconnect,
         disconnect_point,
      })
   });
   Located { dm, guild_afk }
}

/// Rejects `move_cb == disconnect` and any address alias between `dm_idle` and
/// `{move_cb, disconnect}` while keeping independent locator failures isolated.
fn validate_targets(
   dm: Result<usize, String>,
   afk: Result<call_idle::GuildAfk, String>,
) -> (Result<usize, String>, Result<call_idle::GuildAfk, String>) {
   let dm = dm.map_err(|err| format!("dm_idle: {err}"));
   let afk = afk.map_err(|err| format!("guild_afk: {err}"));
   match (dm, afk) {
      (Ok(dm_addr), Ok(found)) if dm_addr == found.move_cb || dm_addr == found.disconnect => {
         let msg = format!("dm_idle and guild_afk resolved the same address {dm_addr:#x}");
         (Err(msg.clone()), Err(msg))
      },
      (dm, Ok(found)) if found.move_cb == found.disconnect => {
         let msg = format!(
            "guild_afk resolved the same address {:#x} for move and disconnect",
            found.move_cb
         );
         (dm, Err(msg))
      },
      (dm, afk) => (dm, afk),
   }
}

/// Hooks the DM call idle check from [`crate::prepare`], before Discord's
/// threads run.
pub fn install_dm(image: &Image<'static>, found: Result<DmHook, String>) {
   let target = match found {
      Ok(target) => target,
      Err(err) => {
         log::warn!("call idle: {err}, {DM_STAY}");
         return;
      },
   };
   // SAFETY: runs from `prepare` before Discord's threads start; `dm_idle_shim`
   // preserves all registers on passthrough and matches `Option<ChannelId>`'s
   // `(rax, rdx)` return convention on early return without owning arguments.
   unsafe {
      attach(
         image,
         "dm_idle",
         DM_STAY,
         target.func,
         &target.point,
         dm_idle_shim as *const () as usize,
         &DM_IDLE,
      );
   }
}

/// Hooks both guild AFK timeout callbacks from [`crate::prepare`], before
/// Discord's threads run.
pub fn install_guild_afk(image: &Image<'static>, found: Result<GuildAfkHook, String>) {
   let target = match found {
      Ok(target) => target,
      Err(err) => {
         log::warn!("call idle: {err}, {AFK_STAY}");
         return;
      },
   };
   // SAFETY: runs from `prepare` before Discord's threads start; each naked
   // shim preserves all registers on passthrough and returns `()` on early
   // return without owning arguments to drop.
   let moved = unsafe {
      attach(
         image,
         "afk_move",
         AFK_STAY,
         target.move_cb,
         &target.move_point,
         afk_move_shim as *const () as usize,
         &AFK_MOVE,
      )
   };
   if !moved {
      return;
   }
   // SAFETY: as above, for the void guild AFK disconnect callback.
   unsafe {
      attach(
         image,
         "afk_disconnect",
         AFK_STAY,
         target.disconnect,
         &target.disconnect_point,
         afk_disconnect_shim as *const () as usize,
         &AFK_DISCONNECT,
      );
   }
}

/// Enables suppression for each supported kind in `disabled` and restores the
/// rest.
pub fn set_disabled(disabled: impl IntoIterator<Item = IdleKind>) {
   let mut next = 0u8;
   for kind in disabled {
      match kind {
         IdleKind::DmCall => next |= DM_BIT,
         IdleKind::GuildAfk => next |= AFK_BIT,
      }
   }
   if !supports(IdleKind::DmCall) {
      next &= !DM_BIT;
   }
   if !supports(IdleKind::GuildAfk) {
      next &= !AFK_BIT;
   }
   if DISABLED.swap(next, Ordering::AcqRel) != next {
      log::info!(
         "call idle: dmCall disabled={}, guildAfk disabled={}",
         next & DM_BIT != 0,
         next & AFK_BIT != 0,
      );
   }
}

/// Attaches `detour` at pre-resolved `point` for `func`, publishing the
/// trampoline into `slot`.
///
/// # Safety
///
/// As for [`crate::attach_hook_point`].
unsafe fn attach(
   image: &Image<'static>,
   label: &str,
   impact: &str,
   func: usize,
   point: &HookPoint,
   detour: usize,
   slot: &AtomicUsize,
) -> bool {
   // SAFETY: forwarded from the caller.
   match unsafe {
      crate::attach_hook_point(image, func, point, detour, |original| {
         slot.store(original.unwrap_or(0), Ordering::Release);
      })
   } {
      Ok(_) => {
         log::info!("call idle: hooked {label} @ {func:#x}");
         true
      },
      Err(err) => {
         log::warn!("call idle: {label}: {err}, {impact}");
         false
      },
   }
}

/// Returns `Option::None` (`rax = 0, rdx = 0`) while [`DM_BIT`] is set in
/// [`DISABLED`], else tail-jumps to the original solo-in-DM-call check
/// untouched.
#[unsafe(naked)]
extern "C" fn dm_idle_shim() {
   core::arch::naked_asm!(
      "test byte ptr [rip + {flags}], {mask}",
      "jz 2f",
      "xor eax, eax",
      "xor edx, edx",
      "ret",
      "2:",
      "jmp qword ptr [rip + {original}]",
      flags = sym DISABLED,
      mask = const DM_BIT,
      original = sym DM_IDLE,
   );
}

/// Returns immediately while [`AFK_BIT`] is set in [`DISABLED`], else
/// tail-jumps to the original guild AFK move callback untouched.
#[unsafe(naked)]
extern "C" fn afk_move_shim() {
   core::arch::naked_asm!(
      "test byte ptr [rip + {flags}], {mask}",
      "jz 2f",
      "ret",
      "2:",
      "jmp qword ptr [rip + {original}]",
      flags = sym DISABLED,
      mask = const AFK_BIT,
      original = sym AFK_MOVE,
   );
}

/// Returns immediately while [`AFK_BIT`] is set in [`DISABLED`], else
/// tail-jumps to the original guild AFK disconnect callback untouched.
#[unsafe(naked)]
extern "C" fn afk_disconnect_shim() {
   core::arch::naked_asm!(
      "test byte ptr [rip + {flags}], {mask}",
      "jz 2f",
      "ret",
      "2:",
      "jmp qword ptr [rip + {original}]",
      flags = sym DISABLED,
      mask = const AFK_BIT,
      original = sym AFK_DISCONNECT,
   );
}

#[cfg(test)]
static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub struct TestHooksGuard {
   _lock: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl Drop for TestHooksGuard {
   fn drop(&mut self) {
      DISABLED.store(0, Ordering::Release);
      DM_IDLE.store(0, Ordering::Release);
      AFK_MOVE.store(0, Ordering::Release);
      AFK_DISCONNECT.store(0, Ordering::Release);
   }
}

#[cfg(test)]
fn test_hook_addrs(dm: usize, afk_move: usize, afk_disconnect: usize) -> TestHooksGuard {
   let lock = TEST_LOCK
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner);
   DISABLED.store(0, Ordering::Release);
   DM_IDLE.store(dm, Ordering::Release);
   AFK_MOVE.store(afk_move, Ordering::Release);
   AFK_DISCONNECT.store(afk_disconnect, Ordering::Release);
   TestHooksGuard { _lock: lock }
}

#[cfg(test)]
pub fn test_hooks(dm: bool, afk_move: bool, afk_disconnect: bool) -> TestHooksGuard {
   test_hook_addrs(
      usize::from(dm),
      usize::from(afk_move),
      usize::from(afk_disconnect),
   )
}

#[cfg(test)]
pub fn is_disabled(kind: IdleKind) -> bool {
   let bit = match kind {
      IdleKind::DmCall => DM_BIT,
      IdleKind::GuildAfk => AFK_BIT,
   };
   DISABLED.load(Ordering::Acquire) & bit != 0
}

#[cfg(test)]
mod tests {
   use super::*;

   static DM_CALLS: AtomicUsize = AtomicUsize::new(0);
   static DM_ARGS: [AtomicUsize; 4] = [const { AtomicUsize::new(0) }; 4];
   static AFK_MOVE_CALLS: AtomicUsize = AtomicUsize::new(0);
   static AFK_MOVE_ARGS: [AtomicUsize; 6] = [const { AtomicUsize::new(0) }; 6];
   static AFK_DISCONNECT_CALLS: AtomicUsize = AtomicUsize::new(0);
   static AFK_DISCONNECT_ARGS: [AtomicUsize; 6] = [const { AtomicUsize::new(0) }; 6];

   const DM_EXPECTED_TAG: u64 = 1;
   const DM_EXPECTED_CHANNEL: u64 = 0x1122_3344_5566_7788;

   extern "C" fn record_dm_idle(arg0: usize, arg1: usize, arg2: usize, arg3: usize) {
      DM_CALLS.fetch_add(1, Ordering::AcqRel);
      DM_ARGS[0].store(arg0, Ordering::Release);
      DM_ARGS[1].store(arg1, Ordering::Release);
      DM_ARGS[2].store(arg2, Ordering::Release);
      DM_ARGS[3].store(arg3, Ordering::Release);
   }

   /// Dummy `dm_idle` original recording its 4 register args and returning
   /// `(rax = DM_EXPECTED_TAG, rdx = DM_EXPECTED_CHANNEL)`.
   #[cfg(windows)]
   #[unsafe(naked)]
   extern "C" fn fake_dm_idle() {
      core::arch::naked_asm!(
         "sub rsp, 40",
         "call {record}",
         "mov rax, {tag}",
         "mov rdx, {channel}",
         "add rsp, 40",
         "ret",
         record = sym record_dm_idle,
         tag = const DM_EXPECTED_TAG,
         channel = const DM_EXPECTED_CHANNEL,
      );
   }

   #[cfg(not(windows))]
   #[unsafe(naked)]
   extern "C" fn fake_dm_idle() {
      core::arch::naked_asm!(
         "sub rsp, 8",
         "call {record}",
         "mov rax, {tag}",
         "mov rdx, {channel}",
         "add rsp, 8",
         "ret",
         record = sym record_dm_idle,
         tag = const DM_EXPECTED_TAG,
         channel = const DM_EXPECTED_CHANNEL,
      );
   }

   /// Calls [`dm_idle_shim`] with 4 register args, pre-poisoning `rax` to `-1`,
   /// and captures the returned `(rax, rdx)` pair into `out`.
   #[cfg(windows)]
   #[unsafe(naked)]
   unsafe extern "C" fn invoke_dm_idle_shim(
      _a: usize,
      _b: usize,
      _c: usize,
      _d: usize,
      _out: *mut [u64; 2],
   ) {
      core::arch::naked_asm!(
         "push rbx",
         "mov rbx, qword ptr [rsp + 48]",
         "sub rsp, 32",
         "mov rax, -1",
         "call {shim}",
         "mov qword ptr [rbx], rax",
         "mov qword ptr [rbx + 8], rdx",
         "add rsp, 32",
         "pop rbx",
         "ret",
         shim = sym dm_idle_shim,
      );
   }

   #[cfg(not(windows))]
   #[unsafe(naked)]
   unsafe extern "C" fn invoke_dm_idle_shim(
      _a: usize,
      _b: usize,
      _c: usize,
      _d: usize,
      _out: *mut [u64; 2],
   ) {
      core::arch::naked_asm!(
         "push rbx",
         "mov rbx, r8",
         "mov rax, -1",
         "call {shim}",
         "mov qword ptr [rbx], rax",
         "mov qword ptr [rbx + 8], rdx",
         "pop rbx",
         "ret",
         shim = sym dm_idle_shim,
      );
   }

   extern "C" fn fake_afk_move(
      arg0: usize,
      arg1: usize,
      arg2: usize,
      arg3: usize,
      arg4: usize,
      arg5: usize,
   ) {
      AFK_MOVE_CALLS.fetch_add(1, Ordering::AcqRel);
      for (slot, val) in AFK_MOVE_ARGS
         .iter()
         .zip([arg0, arg1, arg2, arg3, arg4, arg5])
      {
         slot.store(val, Ordering::Release);
      }
   }

   extern "C" fn fake_afk_disconnect(
      arg0: usize,
      arg1: usize,
      arg2: usize,
      arg3: usize,
      arg4: usize,
      arg5: usize,
   ) {
      AFK_DISCONNECT_CALLS.fetch_add(1, Ordering::AcqRel);
      for (slot, val) in AFK_DISCONNECT_ARGS
         .iter()
         .zip([arg0, arg1, arg2, arg3, arg4, arg5])
      {
         slot.store(val, Ordering::Release);
      }
   }

   #[test]
   fn parses_known_idle_kinds_only() {
      assert_eq!("dmCall".parse::<IdleKind>(), Ok(IdleKind::DmCall));
      assert_eq!("guildAfk".parse::<IdleKind>(), Ok(IdleKind::GuildAfk));
      assert_eq!("".parse::<IdleKind>(), Err(()));
      assert_eq!("dm".parse::<IdleKind>(), Err(()));
      assert_eq!("DMCall".parse::<IdleKind>(), Err(()));
      assert_eq!("guildAFK".parse::<IdleKind>(), Err(()));
   }

   #[test]
   fn supports_and_ready_require_all_hooks_per_kind() {
      for dm in [false, true] {
         for afk_move in [false, true] {
            for afk_disconnect in [false, true] {
               let _guard = test_hooks(dm, afk_move, afk_disconnect);
               let afk = afk_move && afk_disconnect;
               assert_eq!(supports(IdleKind::DmCall), dm);
               assert_eq!(supports(IdleKind::GuildAfk), afk);
               assert_eq!(ready(), dm || afk);
            }
         }
      }
   }

   #[test]
   fn set_disabled_only_enables_supported_kinds() {
      {
         let _guard = test_hooks(true, true, false);
         set_disabled([IdleKind::DmCall, IdleKind::GuildAfk]);
         assert!(is_disabled(IdleKind::DmCall));
         assert!(!is_disabled(IdleKind::GuildAfk));
         set_disabled([]);
         assert!(!is_disabled(IdleKind::DmCall));
         assert!(!is_disabled(IdleKind::GuildAfk));
      }
      {
         let _guard = test_hooks(true, false, true);
         set_disabled([IdleKind::DmCall, IdleKind::GuildAfk]);
         assert!(is_disabled(IdleKind::DmCall));
         assert!(!is_disabled(IdleKind::GuildAfk));
         set_disabled([]);
         assert!(!is_disabled(IdleKind::DmCall));
         assert!(!is_disabled(IdleKind::GuildAfk));
      }
      {
         let _guard = test_hooks(false, true, true);
         set_disabled([IdleKind::DmCall, IdleKind::GuildAfk]);
         assert!(!is_disabled(IdleKind::DmCall));
         assert!(is_disabled(IdleKind::GuildAfk));
         set_disabled([]);
         assert!(!is_disabled(IdleKind::GuildAfk));
      }
      {
         let _guard = test_hooks(true, true, true);
         set_disabled([
            IdleKind::DmCall,
            IdleKind::DmCall,
            IdleKind::GuildAfk,
            IdleKind::GuildAfk,
         ]);
         assert!(is_disabled(IdleKind::DmCall));
         assert!(is_disabled(IdleKind::GuildAfk));
         set_disabled([IdleKind::DmCall]);
         assert!(is_disabled(IdleKind::DmCall));
         assert!(!is_disabled(IdleKind::GuildAfk));
         set_disabled([IdleKind::GuildAfk, IdleKind::GuildAfk]);
         assert!(!is_disabled(IdleKind::DmCall));
         assert!(is_disabled(IdleKind::GuildAfk));
         set_disabled([]);
         assert!(!is_disabled(IdleKind::DmCall));
         assert!(!is_disabled(IdleKind::GuildAfk));
      }
   }

   #[test]
   fn validate_targets_rejects_aliases_without_blocking_independent_failures() {
      let afk = |move_cb, disconnect| {
         Ok(call_idle::GuildAfk {
            move_cb,
            disconnect,
         })
      };

      let (dm, guild) = validate_targets(Ok(0x1000), afk(0x2000, 0x3000));
      assert_eq!(dm, Ok(0x1000));
      assert!(guild.is_ok());

      let (dm, guild) = validate_targets(Err("missing".to_owned()), afk(0x2000, 0x3000));
      assert!(dm.is_err());
      assert!(guild.is_ok());

      let (dm, guild) = validate_targets(Ok(0x1000), Err("missing".to_owned()));
      assert_eq!(dm, Ok(0x1000));
      assert!(guild.is_err());

      let (dm, guild) = validate_targets(Ok(0x1000), afk(0x2000, 0x2000));
      assert_eq!(dm, Ok(0x1000));
      assert!(guild.is_err());

      let (dm, guild) = validate_targets(Ok(0x2000), afk(0x2000, 0x3000));
      assert!(dm.is_err());
      assert!(guild.is_err());

      let (dm, guild) = validate_targets(Ok(0x3000), afk(0x2000, 0x3000));
      assert!(dm.is_err());
      assert!(guild.is_err());

      let (dm, guild) = validate_targets(Ok(0x2000), afk(0x2000, 0x2000));
      assert!(dm.is_err());
      assert!(guild.is_err());
   }

   fn reset_shim_counters() {
      DM_CALLS.store(0, Ordering::Release);
      AFK_MOVE_CALLS.store(0, Ordering::Release);
      AFK_DISCONNECT_CALLS.store(0, Ordering::Release);
      for slot in &DM_ARGS {
         slot.store(0, Ordering::Release);
      }
      for slot in &AFK_MOVE_ARGS {
         slot.store(0, Ordering::Release);
      }
      for slot in &AFK_DISCONNECT_ARGS {
         slot.store(0, Ordering::Release);
      }
   }

   fn call_dm_shim(arg0: usize, arg1: usize, arg2: usize, arg3: usize) -> [u64; 2] {
      let mut out = [u64::MAX; 2];
      // SAFETY: caller installs `fake_dm_idle` in `DM_IDLE`, and `out` is valid.
      unsafe { invoke_dm_idle_shim(arg0, arg1, arg2, arg3, &raw mut out) };
      out
   }

   #[test]
   fn dm_idle_shim_forwards_or_suppresses() {
      let _guard = test_hook_addrs(fake_dm_idle as *const () as usize, 1, 1);
      reset_shim_counters();

      // Passthrough with suppression off.
      assert_eq!(
         call_dm_shim(0x11, 0x2222_3333_4444_5555, 0x3333_4444_5555_6666, 0x44),
         [DM_EXPECTED_TAG, DM_EXPECTED_CHANNEL]
      );
      assert_eq!(DM_CALLS.load(Ordering::Acquire), 1);
      assert_eq!(
         DM_ARGS.each_ref().map(|slot| slot.load(Ordering::Acquire)),
         [0x11, 0x2222_3333_4444_5555, 0x3333_4444_5555_6666, 0x44]
      );

      // Guild AFK suppression does not suppress DM call idle.
      set_disabled([IdleKind::GuildAfk]);
      assert_eq!(
         call_dm_shim(0x55, 0x66, 0x77, 0x88),
         [DM_EXPECTED_TAG, DM_EXPECTED_CHANNEL]
      );
      assert_eq!(DM_CALLS.load(Ordering::Acquire), 2);
      assert_eq!(
         DM_ARGS.each_ref().map(|slot| slot.load(Ordering::Acquire)),
         [0x55, 0x66, 0x77, 0x88]
      );

      // DM call suppression returns `(0, 0)` without calling original.
      set_disabled([IdleKind::DmCall]);
      assert_eq!(
         call_dm_shim(0xAA, 0xBBBB_CCCC_DDDD_EEEE, 0xCCCC_DDDD_EEEE_FFFF, 0xDD),
         [0, 0]
      );
      assert_eq!(DM_CALLS.load(Ordering::Acquire), 2);

      // Both suppressed, then restored.
      set_disabled([IdleKind::DmCall, IdleKind::GuildAfk]);
      assert_eq!(call_dm_shim(1, 2, 3, 4), [0, 0]);
      assert_eq!(DM_CALLS.load(Ordering::Acquire), 2);

      set_disabled([]);
      assert_eq!(
         call_dm_shim(0xA1, 0xA2, 0xA3, 0xA4),
         [DM_EXPECTED_TAG, DM_EXPECTED_CHANNEL]
      );
      assert_eq!(DM_CALLS.load(Ordering::Acquire), 3);
   }

   #[test]
   fn guild_afk_shims_forward_or_suppress() {
      type Void6 = extern "C" fn(usize, usize, usize, usize, usize, usize);

      let _guard = test_hook_addrs(
         1,
         fake_afk_move as *const () as usize,
         fake_afk_disconnect as *const () as usize,
      );
      reset_shim_counters();

      // SAFETY: the naked shims forward untouched to `fake_afk_*` when
      // unsuppressed and return `()` immediately when suppressed.
      let call_move: Void6 =
         unsafe { std::mem::transmute::<extern "C" fn(), Void6>(afk_move_shim) };
      let call_disconnect: Void6 =
         unsafe { std::mem::transmute::<extern "C" fn(), Void6>(afk_disconnect_shim) };

      // Passthrough with suppression off.
      call_move(1, 2, 3, 4, 5, 6);
      call_disconnect(10, 20, 30, 40, 50, 60);
      assert_eq!(AFK_MOVE_CALLS.load(Ordering::Acquire), 1);
      assert_eq!(
         AFK_MOVE_ARGS
            .each_ref()
            .map(|slot| slot.load(Ordering::Acquire)),
         [1, 2, 3, 4, 5, 6]
      );
      assert_eq!(AFK_DISCONNECT_CALLS.load(Ordering::Acquire), 1);
      assert_eq!(
         AFK_DISCONNECT_ARGS
            .each_ref()
            .map(|slot| slot.load(Ordering::Acquire)),
         [10, 20, 30, 40, 50, 60]
      );

      // DM call suppression does not suppress guild AFK callbacks.
      set_disabled([IdleKind::DmCall]);
      call_move(7, 8, 9, 10, 11, 12);
      call_disconnect(13, 14, 15, 16, 17, 18);
      assert_eq!(AFK_MOVE_CALLS.load(Ordering::Acquire), 2);
      assert_eq!(
         AFK_MOVE_ARGS
            .each_ref()
            .map(|slot| slot.load(Ordering::Acquire)),
         [7, 8, 9, 10, 11, 12]
      );
      assert_eq!(AFK_DISCONNECT_CALLS.load(Ordering::Acquire), 2);
      assert_eq!(
         AFK_DISCONNECT_ARGS
            .each_ref()
            .map(|slot| slot.load(Ordering::Acquire)),
         [13, 14, 15, 16, 17, 18]
      );

      // Guild AFK suppression returns early without calling originals.
      set_disabled([IdleKind::GuildAfk]);
      call_move(91, 92, 93, 94, 95, 96);
      call_disconnect(81, 82, 83, 84, 85, 86);
      assert_eq!(AFK_MOVE_CALLS.load(Ordering::Acquire), 2);
      assert_eq!(AFK_DISCONNECT_CALLS.load(Ordering::Acquire), 2);

      // Both suppressed, then restored.
      set_disabled([IdleKind::DmCall, IdleKind::GuildAfk]);
      call_move(1, 2, 3, 4, 5, 6);
      call_disconnect(1, 2, 3, 4, 5, 6);
      assert_eq!(AFK_MOVE_CALLS.load(Ordering::Acquire), 2);
      assert_eq!(AFK_DISCONNECT_CALLS.load(Ordering::Acquire), 2);

      set_disabled([]);
      call_move(21, 22, 23, 24, 25, 26);
      call_disconnect(31, 32, 33, 34, 35, 36);
      assert_eq!(AFK_MOVE_CALLS.load(Ordering::Acquire), 3);
      assert_eq!(AFK_DISCONNECT_CALLS.load(Ordering::Acquire), 3);
   }
}
