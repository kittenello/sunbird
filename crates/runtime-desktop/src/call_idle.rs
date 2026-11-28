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
      AtomicBool,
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

static DISABLE_DM_CALL: AtomicBool = AtomicBool::new(false);
static DISABLE_GUILD_AFK: AtomicBool = AtomicBool::new(false);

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

/// Hooks the DM call idle check and both guild AFK timeout callbacks from
/// [`crate::prepare`], before Discord's threads run.
pub fn install(image: &Image<'static>, ix: &Index<'_>) {
   install_dm(image, ix);
   install_guild_afk(image, ix);
}

fn install_dm(image: &Image<'static>, ix: &Index<'_>) {
   let func = match call_idle::dm_idle(ix) {
      Ok(func) => func,
      Err(err) => {
         log::warn!("call idle: dm_idle: {err}, DM call idle stays active");
         return;
      },
   };
   let point = match desktop::hook_point(image, func) {
      Ok(point) => point,
      Err(err) => {
         log::warn!("call idle: dm_idle: {err}");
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
         func,
         &point,
         dm_idle_shim as *const () as usize,
         &DM_IDLE,
      );
   }
}

fn install_guild_afk(image: &Image<'static>, ix: &Index<'_>) {
   let found = match call_idle::guild_afk(ix) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("call idle: guild_afk: {err}, guild AFK timeouts stay active");
         return;
      },
   };
   if found.move_cb == found.disconnect {
      log::warn!(
         "call idle: guild_afk resolved the same address {:#x} for move and disconnect, guild AFK \
          timeouts stay active",
         found.move_cb
      );
      return;
   }
   let move_point = match desktop::hook_point(image, found.move_cb) {
      Ok(point) => point,
      Err(err) => {
         log::warn!("call idle: afk_move: {err}, guild AFK timeouts stay active");
         return;
      },
   };
   let disconnect_point = match desktop::hook_point(image, found.disconnect) {
      Ok(point) => point,
      Err(err) => {
         log::warn!("call idle: afk_disconnect: {err}, guild AFK timeouts stay active");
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
         found.move_cb,
         &move_point,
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
         found.disconnect,
         &disconnect_point,
         afk_disconnect_shim as *const () as usize,
         &AFK_DISCONNECT,
      );
   }
}

/// Enables suppression for each supported kind in `disabled` and restores the
/// rest.
pub fn set_disabled(disabled: impl IntoIterator<Item = IdleKind>) {
   let (mut dm, mut afk) = (false, false);
   for kind in disabled {
      match kind {
         IdleKind::DmCall => dm = true,
         IdleKind::GuildAfk => afk = true,
      }
   }
   let dm = dm && supports(IdleKind::DmCall);
   let afk = afk && supports(IdleKind::GuildAfk);
   let dm_changed = DISABLE_DM_CALL.swap(dm, Ordering::AcqRel) != dm;
   let afk_changed = DISABLE_GUILD_AFK.swap(afk, Ordering::AcqRel) != afk;
   if dm_changed || afk_changed {
      log::info!("call idle: dmCall disabled={dm}, guildAfk disabled={afk}");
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
         log::warn!("call idle: {label}: {err}");
         false
      },
   }
}

/// Returns `Option::None` (`rax = 0, rdx = 0`) while [`DISABLE_DM_CALL`] is
/// set, else tail-jumps to the original solo-in-DM-call check untouched.
#[unsafe(naked)]
extern "C" fn dm_idle_shim() {
   core::arch::naked_asm!(
      "cmp byte ptr [rip + {disabled}], 0",
      "je 2f",
      "xor eax, eax",
      "xor edx, edx",
      "ret",
      "2:",
      "jmp qword ptr [rip + {original}]",
      disabled = sym DISABLE_DM_CALL,
      original = sym DM_IDLE,
   );
}

/// Returns immediately while [`DISABLE_GUILD_AFK`] is set, else tail-jumps to
/// the original guild AFK move callback untouched.
#[unsafe(naked)]
extern "C" fn afk_move_shim() {
   core::arch::naked_asm!(
      "cmp byte ptr [rip + {disabled}], 0",
      "je 2f",
      "ret",
      "2:",
      "jmp qword ptr [rip + {original}]",
      disabled = sym DISABLE_GUILD_AFK,
      original = sym AFK_MOVE,
   );
}

/// Returns immediately while [`DISABLE_GUILD_AFK`] is set, else tail-jumps to
/// the original guild AFK disconnect callback untouched.
#[unsafe(naked)]
extern "C" fn afk_disconnect_shim() {
   core::arch::naked_asm!(
      "cmp byte ptr [rip + {disabled}], 0",
      "je 2f",
      "ret",
      "2:",
      "jmp qword ptr [rip + {original}]",
      disabled = sym DISABLE_GUILD_AFK,
      original = sym AFK_DISCONNECT,
   );
}

#[cfg(test)]
pub(crate) struct TestHooksGuard {
   _lock: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl Drop for TestHooksGuard {
   fn drop(&mut self) {
      DISABLE_DM_CALL.store(false, Ordering::Release);
      DISABLE_GUILD_AFK.store(false, Ordering::Release);
      DM_IDLE.store(0, Ordering::Release);
      AFK_MOVE.store(0, Ordering::Release);
      AFK_DISCONNECT.store(0, Ordering::Release);
   }
}

#[cfg(test)]
pub(crate) fn test_hooks(dm: bool, afk_move: bool, afk_disconnect: bool) -> TestHooksGuard {
   static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
   let lock = TEST_LOCK
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner);
   DISABLE_DM_CALL.store(false, Ordering::Release);
   DISABLE_GUILD_AFK.store(false, Ordering::Release);
   DM_IDLE.store(usize::from(dm), Ordering::Release);
   AFK_MOVE.store(usize::from(afk_move), Ordering::Release);
   AFK_DISCONNECT.store(usize::from(afk_disconnect), Ordering::Release);
   TestHooksGuard { _lock: lock }
}

#[cfg(test)]
pub(crate) fn is_disabled(kind: IdleKind) -> bool {
   match kind {
      IdleKind::DmCall => DISABLE_DM_CALL.load(Ordering::Acquire),
      IdleKind::GuildAfk => DISABLE_GUILD_AFK.load(Ordering::Acquire),
   }
}

#[cfg(test)]
mod tests {
   use super::*;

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
      {
         let _guard = test_hooks(false, false, false);
         assert!(!supports(IdleKind::DmCall));
         assert!(!supports(IdleKind::GuildAfk));
         assert!(!ready());
      }
      {
         let _guard = test_hooks(true, false, false);
         assert!(supports(IdleKind::DmCall));
         assert!(!supports(IdleKind::GuildAfk));
         assert!(ready());
      }
      {
         let _guard = test_hooks(false, true, false);
         assert!(!supports(IdleKind::DmCall));
         assert!(!supports(IdleKind::GuildAfk));
         assert!(!ready());
      }
      {
         let _guard = test_hooks(false, false, true);
         assert!(!supports(IdleKind::DmCall));
         assert!(!supports(IdleKind::GuildAfk));
         assert!(!ready());
      }
      {
         let _guard = test_hooks(false, true, true);
         assert!(!supports(IdleKind::DmCall));
         assert!(supports(IdleKind::GuildAfk));
         assert!(ready());
      }
      {
         let _guard = test_hooks(true, true, true);
         assert!(supports(IdleKind::DmCall));
         assert!(supports(IdleKind::GuildAfk));
         assert!(ready());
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
         let _guard = test_hooks(false, true, true);
         set_disabled([IdleKind::DmCall, IdleKind::GuildAfk]);
         assert!(!is_disabled(IdleKind::DmCall));
         assert!(is_disabled(IdleKind::GuildAfk));
         set_disabled([]);
         assert!(!is_disabled(IdleKind::GuildAfk));
      }
   }
}
