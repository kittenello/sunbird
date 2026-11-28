type IdleKind = "dmCall" | "guildAfk";

const disableCallIdle = phoenix.ui.disableCallIdle;

if (!disableCallIdle) {
  phoenix.log.warn("call idle suppression is unavailable on this build of Phoenix");
} else {
  const holds = new Map<IdleKind, Phoenix.Remover>();

  const sync = (kind: IdleKind, disable: boolean) => {
    const restore = holds.get(kind);
    if (disable && !restore) {
      try {
        holds.set(kind, disableCallIdle(kind));
      } catch (err) {
        phoenix.log.warn(`${kind}: ${err}`);
      }
    } else if (!disable && restore) {
      holds.delete(kind);
      restore();
    }
  };

  const settings = phoenix.settings.define({
    dmCall: {
      type: "switch",
      title: "Disable DM call idle disconnect",
      description: "Stay in DM calls even when alone for over 3 minutes",
      default: true,
      onChange: (on) => sync("dmCall", on),
    },
    guildAfk: {
      type: "switch",
      title: "Disable server AFK move and disconnect",
      description: "Prevent moving to the server AFK channel or disconnecting for inactivity",
      default: true,
      onChange: (on) => sync("guildAfk", on),
    },
  });

  sync("dmCall", settings.dmCall);
  sync("guildAfk", settings.guildAfk);
}
