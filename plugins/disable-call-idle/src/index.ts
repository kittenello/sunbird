type IdleKind = Phoenix.CallIdleKind;

const KINDS: readonly IdleKind[] = ["dmCall", "guildAfk"];

const SWITCHES: Record<IdleKind, { title: string; description: string }> = {
  dmCall: {
    title: "Disable DM call idle disconnect",
    description: "Stay in DM calls even when alone for over 3 minutes",
  },
  guildAfk: {
    title: "Disable server AFK move and disconnect",
    description: "Prevent moving to the server AFK channel or disconnecting for inactivity",
  },
};

const disableCallIdle = phoenix.ui.disableCallIdle;

if (!disableCallIdle) {
  phoenix.log.warn(
    "call idle suppression is unavailable on this build (Windows and Linux x86-64 Desktop Phoenix only)",
  );
} else {
  const supported = new Set<IdleKind>(disableCallIdle.supported);
  const available: IdleKind[] = [];
  for (const kind of KINDS) {
    if (supported.has(kind)) {
      available.push(kind);
    } else {
      phoenix.log.warn(`${kind}: call idle suppression is unavailable on this build`);
    }
  }

  if (available.length > 0) {
    const holds = new Map<IdleKind, Phoenix.Remover>();

    const sync = (kind: IdleKind, disable: boolean, interactive = false) => {
      const restore = holds.get(kind);
      if (disable && !restore) {
        try {
          holds.set(kind, disableCallIdle(kind));
        } catch (err) {
          phoenix.log.warn(`${kind}: ${err}`);
          if (interactive) {
            phoenix.ui.toast(`Failed to enable ${kind} suppression: ${err}`);
          }
        }
      } else if (!disable && restore) {
        try {
          restore();
          holds.delete(kind);
        } catch (err) {
          phoenix.log.warn(`${kind}: ${err}`);
          if (interactive) {
            phoenix.ui.toast(`Failed to restore ${kind} suppression: ${err}`);
          }
        }
      }
    };

    const schema: Record<string, Extract<Phoenix.SettingSpec, { type: "switch" }>> = {};
    for (const kind of available) {
      const { title, description } = SWITCHES[kind];
      schema[kind] = {
        type: "switch",
        title,
        description,
        default: true,
        onChange: (on) => sync(kind, on, true),
      };
    }

    const settings = phoenix.settings.define(schema);
    for (const kind of available) {
      sync(kind, settings[kind], false);
    }
  }
}
