# Atrium design language

Atrium's UI should feel predictable: controls mean the same thing everywhere,
and their visibility and state follow one rule. This document records the
patterns we want to keep consistent as the portal grows.

## Core rule: hide when unauthorized, disable when unavailable

For any action or button:

1. **No permission / no access → do not render it.**
   - If a user cannot perform an action at all (wrong owner, member looking
     at another user's node, non-admin in an admin-only area), hide the
     control. A disabled button implies "you could do this in the right
     state", which is misleading when the user lacks the role or ownership.
   - Role checks should gate entire sections/tabs where appropriate (for
     example `/admin`), not just disable individual controls inside them.
   - Ownership checks hide per-node owner actions (Restart, Edit settings,
     Remove, volume Edit/Remove) from other users, including administrators
     who do not have access to those mutations. Administrators can still
     upgrade any node because that action is granted to the admin role.

2. **Has permission, but temporarily unavailable → show it, disabled.**
   - Keep the control in place so the layout stays stable and the user can
     see that the action exists. Gray it out (`:disabled`) and explain why
     with a `title` tooltip or nearby hint.
   - Examples:
     - **Upgrade** is always visible on every node card the user can manage.
       It is enabled when the node is online and has a newer release
       available; it is grayed out when the node is already up to date, is
       offline, or another upgrade request is in flight.
     - **Upgrade outdated** is always visible and disabled when the count is
       zero (or a request is in flight).
     - **Restart** stays visible to the owner and is disabled while the node
       is offline.
     - **Add volume** stays visible in an owned node's title bar and is
       disabled when that node is disabled or cannot receive another volume.
     - Save / Create / Add buttons gray out while incomplete or busy.
   - Use busy labels such as `Requesting…`, `Saving…`, `Adding…` instead of
     removing the button.

3. **Do not toggle visibility for transient state.** Visibility should
   depend on permission/role, not on whether a node is up to date, online,
   loading, or busy. Those states change frequently and should only change
   the disabled state and label.

## Button hierarchy and styling

- Use the shared `.btn` styles:
  - default `.btn` for secondary actions (Restart, Edit settings, Upgrade,
    Check again);
  - `.btn.btn-primary` for the main action in a section or form;
  - `.btn.btn-danger` for destructive actions (Remove, Delete);
  - `.btn.btn-xs` for compact row actions.
- Disabled buttons use the global style (`opacity: 0.45`,
  `cursor: not-allowed`, no hover transform/background change). Do not invent
  per-screen disabled colors.
- Keep button placement and order stable so users learn where actions live.
- **Creating a sub-object lives in the top-right of its parent section/tile.**
  The parent tile owns the "new" action for things created inside it:
  - the user section header top-right holds **+ New node**;
  - the node title bar top-right holds **+ Add volume**;
  - the created object appears inside that same user/node tile.
  Do not put top-level "new" actions in the page summary when the object is
  created within a specific user or node tile. Exception: a global action that
  is not scoped to a tile (for example **Upgrade outdated**) may remain in the
  summary.
- In node cards, the node title bar top-right holds version/status pills plus
  the permission-, state-aware actions (Upgrade, Edge toggle for admins, and
  + Add volume for the owner); owner-only lifecycle actions (Restart, Remove)
  live in the footer.
- Every disabled button should have a `title` explaining the reason when the
  reason isn't obvious from the label.

## Node card conventions

- **Title row:** node name followed by its secondary info (location, last
  seen) inline to the right, left-justified, top-left. User headers follow the
  same pattern with node counts/online state inline beside the user name.
- **Nested object creation:** the **+ Add volume** button sits at the far
  right of the node title bar; the volume list and count stay in the node body
  without a second competing action on the right.
- **Version chip:** always show the installed version. Green = up to date,
  yellow = outdated, neutral = version unknown/latest release unknown.
- **Channel chips:** omitted. Releases are always on the stable channel.
- **Status chips:** keep them minimal and meaningful. `Online`/`Offline`
  describes the node agent heartbeat. Storage problems get a red
  `Storage stopped` chip only when the storage role is not running; there is
  no redundant green "Storage running" chip in the normal case.
- **Actions:** show only what the viewer can do. Upgrade is shown for owners
  and admins and disabled when there is nothing to do; owner-only actions are
  hidden from everyone else. There are no manual Start/Stop controls: the
  node agent auto-restarts its storage role and upgrades restart it
  automatically. A single Restart action remains for manual intervention.
- **Warnings/errors:** show them in banners near the top of the card, not as
  extra chips in the header.

## Dialog and edit-form conventions

- Edit dialogs (user settings, node settings, volume settings and similar
  create/edit forms) use one consistent shell: title at the top, form body in
  the middle, actions at the bottom right.
- Do not put a Close button in the dialog header; the bottom-right actions are
  the exit path.
- Clicking the backdrop does **not** dismiss an edit dialog, preventing
  accidental loss of unsaved changes.
- The bottom-right action order is:
  1. **Cancel · ESC** — cancels/closes the dialog; pressing `Escape` does the
     same. The `· ESC` shortcut hint is light/muted.
  2. **Save · ↵** (or the dialog's primary create verb) — submits the form;
     pressing `Enter` in a field does the same. The `· ↵` hint uses a light
     return-arrow icon.
- Every edit/create form is a real `<form>` with a submit button so keyboard
  Enter and mouse click share the same save path. Destructive actions such as
  **Remove user** stay on the left side of the footer.

## Storage meters

Use one consistent storage-meter layout everywhere storage consumption is shown:

`[Label] [progress bar] [used of total] [percent]`

- The left label is **Pool** for the shared mesh pool, or **Volume** for user,
  node and volume storage.
- The right side shows `used of capacity` (for Pool, used of allowance) and the
  percentage on the far right.
- Use the same order for every depth of the hierarchy: user section header,
  node title bar, and each volume tile. Pool sits at the top of the Mesh page.
- Keep the bar width proportional; highlight it when usage exceeds 85%.
- Do not repeat the same storage meter inside a collapsible body when it is
  already shown under the section header.

## Status and feedback

- Use pills for state (`good`, `warn`, `bad`, neutral) and banners for
  errors/warnings/notices. Don't mix a status into a button label.
- Mesh warnings (for example replica-location or over-quota warnings) use the
  same fixed overlay notification stack as action feedback, so they never shift
  page layout. They stay until dismissed or until the condition clears.
- Action feedback (saved settings, requested restart/upgrade, added volume)
  uses fixed overlay notification toasts at the top with a close `×`; they must
  not shift page layout. Multiple toasts stack downward, newest on top.
- Use a clear, single sentence for errors; keep success notices brief and
  auto-dismiss where appropriate.
- Loading states should preserve the page structure and avoid flashing empty
  tables; cached content can revalidate silently while a request runs.
- Destructive actions remain visually distinct and require confirmation when
  they remove data or nodes.

## Applying the rule

When adding a new control, ask in order:

1. Can this user ever perform this action? If no, omit it (and hide the
   surrounding section if nothing inside is usable).
2. If yes, can they perform it right now? If no, render it disabled with a
   reason via `title` or helper text.
3. If yes, render it enabled with the appropriate variant (default, primary,
   danger) and a clear busy label while the request is in flight.
