# ADR-0051 — A cloud flow opens from the copy on this device

- **Status:** accepted (2026-12-09)
- **Date:** 2026-12-09
- **Deciders:** sander
- **Refines:** [ADR-0020](0020-lean-on-the-yjs-ecosystem.md), [ADR-0015](0015-room-connection-owns-access.md)

> **Decision:** the web app keeps a copy of every cloud flow a user opens, in
> IndexedDB, per user and flow. A repeat open renders the canvas from that copy
> and opens the room's socket alongside `flow.get`, waiting on neither. A cold
> load draws the copy of the user last signed in on the device before the auth
> server answers, read-only, and joins the room only once the server confirms
> that user. The copy is a cache and nothing more: the room merges it with the
> server's state through the normal Yjs sync, the server alone says what the
> user may do, and the copy is deleted whenever the server refuses the user,
> the flow is deleted, or the user's sign-in ends.

## Context

A cloud flow's document comes from the server twice: as a snapshot in
`flow.get`, and through the room's sync. Waiting for `flow.get` before building
the Flow Session puts one round trip, and the server's read of the whole
document, between a click and the canvas, and puts the socket behind it. A
flow the user opened a minute ago is the common case, and its document is
almost always unchanged.

Three things make a local copy more than a speed-up, and each needs a rule:

- **Access is the server's to state** ([ADR-0015](0015-room-connection-owns-access.md)).
  A copy on the device is content the user could see when it was stored. It
  says nothing about what they may do now.
- **A copy can hold edits the room never received**: made offline, then the
  tab closed. For an Editor that is offline durability. For someone who has
  since become a Viewer, the room drops those edits, and a copy that kept them
  would show a flow that exists nowhere else.
- **A device is shared.** Copies must not outlive the sign-in that made them,
  nor be readable under another account.

## Decision

### The copy

`CloudFlowCache` (`apps/web/src/session/cloud-flow-cache.ts`) binds the
session's `Y.Doc` to `y-indexeddb`, one database per user id and flow id. The
library stores every update the document receives, from the room or from the
user, and loads the stored document into a fresh session.

Every copy is listed in an index in `localStorage`, written before anything is
stored. IndexedDB cannot be asked portably which databases exist, and a purge
has to find them all; where the index cannot be written, no copy is kept.

### Opening

A cloud Flow Session is built as soon as the user is known: the signed-in user
the auth client holds, or on a cold load the user this device remembers (see
[Opening before the sign-in is confirmed](#opening-before-the-sign-in-is-confirmed)).
Its document fills from whichever source answers first:

1. the copy on the device;
2. the snapshot in `flow.get`, when that query is already cached (a hover
   preload) or answers while no socket is open;
3. the room's sync.

The socket and `flow.get` run side by side. The canvas renders as soon as the
document has content (`sessionContent`); before that the route shows its
loading state, because an empty canvas reads as an empty flow.

A snapshot that arrives while a socket is open is not applied then: the room's
sync carries the same state, and `y-websocket` would send the snapshot back to
the room as if it were an edit. It is held instead
(`holdSeedWhileConnected`). When the sync completes it is dropped. When the
socket closes before the sync completes, the snapshot is applied, so the
canvas renders from it with the status reading "Offline", and the reconnect
merges it with the room's state.

### Access

A session built before the server has spoken is **read-only**
(`awaitAccess`). It becomes writable when the server says so, by either route:
the role in `flow.get` (`confirmCloudAccess`), or the room's access message.
The room's statement wins and keeps winning for the life of the session, as in
ADR-0015. A session built with the role already known (a cached `flow.get`)
starts with that role. `flow.get` never goes stale on its own, because a
refetched document would be thrown away; so when a flow opens on an answer
older than 30 seconds, the layout asks once more (`revalidateFlowAccess`), and
asks `flow.getMeta`: the same access rule and the same role, without the
document. A newer role it answers is carried into the cached `flow.get`
(`syncFlowAccess`) with that answer's document kept as it was; a refusal
refuses the user. The settings page reads `flow.getMeta` too, so neither
downloads the flow's document.

The editing surface follows the session's access in place: the canvas bridge
takes the new access (`ReactFlowBridge.setAccess`) and nothing is remounted,
so nodes, selection and viewport stay as they are when a session becomes
writable.

So a copy never grants anything. A Viewer may hold one: it is content they can
already see, their session's document refuses writes, and the room drops
anything a read-only connection sends.

The Flow Session Status is the user's view of this. Until the room has synced
it reads "Connecting…" or "Syncing…", or "Offline" when the room cannot be
reached, over a canvas that came from the copy. Loading the copy or a snapshot
is the document catching up and is not counted as an unsynced edit.

### Opening before the sign-in is confirmed

The device remembers the user last signed in on it (`remembered-user.ts`, in
`localStorage`): their id and name, written whenever the auth server names a
signed-in user. It grants nothing; it only says whose copy to show.

A cold load or reload of a flow URL decides who the flow opens for with
`resolveFlowViewer` (`apps/web/src/account/flow-viewer.ts`):

| What the auth server has said | What opens |
|---|---|
| Not answered yet, and a user is remembered | that user's copy, read-only; the status reads "Checking sign-in…" |
| It cannot be reached, and a user is remembered | that user's copy, read-only; the status reads "Offline · view only", with the count of unsynced edits the copy holds |
| It names the remembered user | the same session carries on, on the normal path |
| It names a different user | the drawn copy goes; the flow opens for the named user |
| Nobody is signed in | the drawn copy goes; the visitor is sent to sign in and back |
| Not answered or unreachable, and nobody is remembered | the loading state, or (unreachable) the sign-in page |

Until the server confirms the user, the session (`awaitSignIn`) joins no room
and the layout asks the server nothing on the user's behalf: no `flow.get`, no
profile. The browser's sign-in may belong to someone else, and a socket or a
`flow.get` would carry it, merging the remembered user's copy into a room under
another user's access. On confirmation (`setCloudSignIn`) the socket opens and
the session gets its access as on any open. While the server cannot be reached
the layout asks it again when the browser comes back online, when the tab gets
focus, and every 15 seconds. Offline with no copy of the flow on the device,
the layout says the server cannot be reached.

A cloud session is registered per user and flow (`cloudSessionKey`), so a
session built for one user is never handed to another.

### Edits the room never confirmed

The index records, per copy, whether it may hold edits the room has not
confirmed. An edit sets the mark; the room's acknowledgement that it stored
everything, received while in sync with write access, clears it.

On the next open of a marked copy the session counts those edits as unsynced.
If the room grants write access, the sync delivers them and the status settles
on "Saved". If the room grants read access only, the edits will never be
accepted: the copy is deleted, so a reload shows the server's flow, and the
status reads "View only · 1 local change not saved". The same deletion applies
to a demotion during a session.

### Purging

| When | What is deleted |
|---|---|
| The room closes with a terminal code (4400–4499: revoked, forbidden, flow gone) | this user's copy of the flow |
| `flow.get`, or a `flow.getMeta` newer than it, answers `FORBIDDEN` or `NOT_FOUND` | this user's copy of the flow |
| The user deletes a flow | every user's copy of it on the device |
| The room grants read access to a copy holding unconfirmed edits | this user's copy of the flow |
| The user's sign-in ends: they sign out, in this tab or another, or the auth server says the session is over | every copy that user holds, and the device's memory of that user |

A session with a purged copy carries on from the network and keeps no copy.

The end of a sign-in is the auth server's to state. The app follows the auth
client's session and purges when it goes from a user to none on the server's
answer (no session, or 401). A page load starts from the remembered user, so a
first answer of "nobody" ends that user's sign-in too. A server that cannot be reached ends nothing: the
auth client keeps the session it had. A room that closes with 1008 (the
socket's credentials were rejected) is not a refusal and deletes nothing by
itself; the session refreshes its credentials and retries.

A purge reaches the other tabs of the browser. The index is in `localStorage`,
so every other tab gets a `storage` event when it changes, and lets go of each
copy it has open that the index no longer lists. Its session carries on from
the network, its next edit does not list the copy again, and the delete of the
database, which waits for every connection to it, completes.

### What still waits on the network

- **Editing after a cold load.** The copy is drawn at once, but stays
  read-only until the auth server confirms the user and the server then states
  their access.
- **A first open on a cold load with nobody remembered**, which waits for the
  auth client's session as before.

The user's Collab colour and icon do not hold the canvas back: the session is
built with what is known, and the room is shown the profile's colour and icon
when `profile.get` answers (`updateCloudUser`). The local flow waits on
nothing: its route asks the server nothing.

## Consequences

- A repeat open paints from IndexedDB. A first open is as before, less the
  wait between `flow.get` and the socket.
- An Editor's offline edits survive a reload and are delivered by the next
  sync.
- A cached open by an Editor whose `flow.get` is not yet cached starts
  read-only and becomes writable a moment later, in place.
- When the copy finishes loading after the socket has opened, `y-websocket`
  sends the loaded state to the room. The room already holds it, so nothing
  changes there; it costs one message.
- The copy is plaintext in IndexedDB, as the local flow is. The end of the
  sign-in is the boundary. A session that expires while no tab of the app is
  open leaves its copies in place until the app next runs and the auth server
  says so; a visitor who signs in as another user in between does not purge
  them, and cannot read them in the editor once the server has named them: a
  copy is opened by user id.
- Before the auth server answers, anyone at the device can see the remembered
  user's copies, read-only, by loading a flow URL. That is the content already
  stored in plaintext on the device; signing out removes both.
- Peers may see a user's presence in a random colour for a moment after a
  cold load, until the profile answers.
- Two tabs on one flow share one database. `y-indexeddb` appends updates, so
  they do not overwrite each other, and each still talks only to the room.
