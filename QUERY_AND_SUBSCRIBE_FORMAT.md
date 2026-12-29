# Query and Subscribe Format

Paneru exposes structured state over the same IPC channel used by `send-cmd`:
a Mach service named `com.github.karinushka.paneru`. The CLI commands below
require a running Paneru daemon.

Requests and responses use MessagePack with named fields over IPC.
The `paneru query` and `paneru subscribe` commands render their results as JSON.

A client written in Rust can skip the JSON entirely by using the
`paneru::types` module (`src/types`): its `wire::Request` and `wire::Response`
are the protocol, and `async-mach-ports` is the transport.

All query responses are a single JSON document. `subscribe` emits
line-delimited JSON, with one complete event object per line.

## Query Commands

```shell
paneru query state --json
paneru query virtual-workspaces --json
paneru query desktops --json
paneru query active --json
```

`--json` is accepted for clarity and is the only output format, so it may be
omitted; callers should include it anyway, in case another format is ever added.

### `paneru query state --json`

Returns the complete state document.

```json
{
  "version": 1,
  "timestamp": 1777740000,
  "active": {
    "display_id": 1,
    "native_workspace_id": 4,
    "virtual_workspace_number": 3,
    "focused_window_id": 321,
    "focused_bundle_id": "com.apple.Terminal",
    "focused_app_name": "Terminal",
    "focused_window_title": "paneru"
  },
  "virtual_workspaces": [
    {
      "number": 1,
      "native_workspace_id": 4,
      "active": false,
      "windows": []
    },
    {
      "number": 2,
      "native_workspace_id": 4,
      "active": false,
      "windows": []
    },
    {
      "number": 3,
      "native_workspace_id": 4,
      "active": true,
      "windows": [
        {
          "window_id": 321,
          "bundle_id": "com.apple.Terminal",
          "app_name": "Terminal",
          "title": "paneru",
          "role": "AXWindow",
          "subrole": "AXStandardWindow",
          "focused": true,
          "floating": false
        }
      ]
    }
  ]
}
```

### `paneru query virtual-workspaces --json`

Returns only the `virtual_workspaces` array from the complete state document.

```json
[
  {
    "number": 1,
    "native_workspace_id": 4,
    "active": false,
    "windows": []
  },
  {
    "number": 2,
    "native_workspace_id": 4,
    "active": false,
    "windows": []
  },
  {
    "number": 3,
    "native_workspace_id": 4,
    "active": true,
    "windows": [
      {
        "window_id": 321,
        "bundle_id": "com.apple.Terminal",
        "app_name": "Terminal",
        "title": "paneru",
        "role": "AXWindow",
        "subrole": "AXStandardWindow",
        "focused": true,
        "floating": false
      }
    ]
  }
]
```

### `paneru query desktops --json`

Returns the `desktops` array of native macOS Spaces across displays in Mission Control order (`number` is 1-based among ordinary Desktops on that display, or `null` for Fullscreen Spaces):

```json
[
  {
    "space_id": 4,
    "uuid": "5B4E2D1A-...",
    "display_id": 1,
    "number": 1,
    "space_index": 0,
    "kind": "desktop",
    "active": true
  }
]
```

### `paneru query active --json`

Returns only the active display, workspace, and focused-window state.

```json
{
  "display_id": 1,
  "native_workspace_id": 4,
  "virtual_workspace_number": 3,
  "focused_window_id": 321,
  "focused_bundle_id": "com.apple.Terminal",
  "focused_app_name": "Terminal",
  "focused_window_title": "paneru"
}
```

## Fields

| Field | Type | Description |
| :--- | :--- | :--- |
| `version` | number | State document format version. Currently `1`. |
| `timestamp` | number | Unix timestamp in seconds when the response was built. |
| `active` | object | Current active display/native workspace/virtual workspace/focused window. |
| `display_id` | number or null | CoreGraphics display id for the active display, when known. |
| `native_workspace_id` | number or null | macOS Space id for the active native workspace, when known. |
| `desktop_number` | number or null | One-based native Desktop number on the active display (`null` on Fullscreen Spaces). |
| `virtual_workspace_number` | number or null | One-based Paneru virtual workspace number, when known. |
| `focused_window_id` | number or null | Focused window id, when known. |
| `focused_bundle_id` | string or null | Bundle id of the focused window's app, when known. |
| `focused_app_name` | string or null | Display name of the focused window's app, when known. |
| `focused_window_title` | string or null | Title of the focused window, when known. |
| `virtual_workspaces` | array | Virtual workspace rows known to Paneru. |
| `number` | number | One-based virtual workspace number. |
| `active` | boolean | Whether this virtual workspace is currently selected. |
| `windows` | array | Managed windows in this virtual workspace row. |
| `window_id` | number | Window id. |
| `bundle_id` | string | Bundle id for the owning application, or an empty string if unknown. |
| `app_name` | string | Display name for the owning application, or an empty string if unknown. |
| `title` | string | Window title, or an empty string if unknown. |
| `role` | string or null | Accessibility role (e.g. `AXWindow`), or null if the window reports none. |
| `subrole` | string or null | Accessibility subrole (e.g. `AXStandardWindow`, `AXDialog`, `AXFloatingWindow`), or null if the window reports none. |
| `focused` | boolean | Whether this window is focused. |
| `floating` | boolean | Whether this window is unmanaged/floating. |
| `column` | number or null | Zero-based column of a tiled window in its strip, left to right; `null` for floating windows. |
| `row` | number or null | Zero-based row of a tiled window within its column, top to bottom; windows tabbed together share a row. |
| `width_share` | number or null | The width a tiled window was given, as a share of its display's padded viewport; the app may show it wider. It can exceed `1`. `null` for floating windows. |

Paneru may include empty `windows` arrays for missing virtual workspace numbers
inside a native workspace so integrations can render stable numbered slots.

## Subscribe Command

```shell
paneru subscribe --json
```

`subscribe` keeps its channel open and writes one JSON event per line. The stream
is intended for integrations such as SketchyBar, so it emits changes that are
useful for keeping a bar in sync: focus changes, native or virtual workspace
changes, managed window-list changes, window title changes, title-bar drags, and
display changes.
Paneru coalesces duplicate internal events from the same ECS tick and skips
events whose relevant state has not changed since the last emitted event.
Consumers should parse each line independently and then call
`paneru query state --json` when they need a full refresh.

### Event Types

```json
{"event":"virtual_workspace_changed","active":{"display_id":1,"native_workspace_id":4,"virtual_workspace_number":3,"focused_window_id":321,"focused_bundle_id":"com.apple.Terminal","focused_app_name":"Terminal","focused_window_title":"paneru"}}
```

Emitted after native Space changes and Paneru virtual workspace switches. Paneru
derives this from both incoming workspace events and ECS active-workspace marker
changes, so integrations receive the event when the visible workspace state
changes.

```json
{"event":"windows_changed","virtual_workspace_number":3,"active":{"display_id":1,"native_workspace_id":4,"virtual_workspace_number":3,"focused_window_id":321,"focused_bundle_id":"com.apple.Terminal","focused_app_name":"Terminal","focused_window_title":"paneru"}}
```

Paneru checks for changes after managed windows are created, destroyed, minimized or restored, and after moving windows between virtual workspaces.
It also checks after processing layout operations from an IPC client or a Lua handler, including edits to hidden workspaces.
The event is emitted when the virtual workspace/window state differs from the last emitted `windows_changed` event.

```json
{"event":"window_focused","window_id":321,"bundle_id":"com.apple.Terminal","title":"paneru","virtual_workspace_number":3}
```

Emitted when focus changes. Paneru derives this from both incoming focus events
and ECS focused-window marker changes, so internally handled focus transitions
are visible to subscribers. The `window_id`, `bundle_id`, `title`, and
`virtual_workspace_number` fields are taken from the final active state for the
tick, so stale lower-level focus notifications are not forwarded with mismatched
window metadata.

```json
{"event":"window_title_changed","window_id":321,"title":"paneru"}
```

Emitted when a window title changes.

```json
{"event":"display_changed","display_id":1}
```

Emitted when display configuration changes. `display_id` can be `null` when the
event is a global display-change notification and Paneru cannot resolve an
active display id.

```json
{"event":"window_dragged","window_id":321,"landing":{"x":400,"y":20,"width":400,"height":748}}
{"event":"window_dragged","window_id":321,"landing":null}
```

Emitted while a tiled window is dragged by its title bar, each time the slot it
would drop into changes, and once more with `landing` `null` when the drag ends,
dropped or cancelled. `landing` is that slot in global display coordinates, with
the other columns already moved aside. It leaves out the window's
`horizontal_padding` and `vertical_padding`, which a window's `frame` in
`query state` includes. While the strip scrolls at a display edge the slot moves
with it, so an event can come every frame. If the slot reaches past the display,
the strip may scroll after the drop to bring the window into view.

```json
{"event":"desktops_changed","desktops":[{"space_id":4,"uuid":"5B4E2D1A-...","display_id":1,"number":1,"space_index":0,"kind":"desktop","active":true}],"active":{"display_id":1,"native_workspace_id":4,"desktop_number":1,"virtual_workspace_number":1,"focused_window_id":321,"focused_bundle_id":"com.apple.Terminal","focused_app_name":"Terminal","focused_window_title":"paneru"}}
```

Emitted when the native macOS Space list or active Space changes (switching, creating, destroying, or reordering Desktops).

## Virtual Workspace Commands

Absolute virtual workspace selection is addressed as a window command:

```shell
paneru send-cmd window virtualnum 3
paneru send-cmd window virtualmovenum 3
paneru send-cmd window virtualsendnum 3
```

The matching config binding names are:

```toml
[bindings]
window_virtualnum_3 = "cmd + alt - 3"
window_virtualmovenum_3 = "cmd + alt + ctrl - 3"
window_virtualsendnum_3 = "cmd + alt + shift - 3"
```

A number that names no workspace creates it. Numbers may have gaps, which
`query state` lists as workspaces without windows.

With `renumber_workspaces`, the virtual workspaces of a macOS Space are numbered
1, 2, 3 and so on without gaps. When one is removed or moved away, those after it
move down a number. Naming the number after the last creates that workspace, and
a higher number does nothing.

## Focusing a window where it is

The IPC requests `WindowSetApply` and `Apply` can focus a window by its ID.
`focus` scrolls the strip to show it, as any focus does.
`focus_in_place` focuses and raises the window while leaving its strip where it
is, whatever `auto_center` and `window_hidden_ratio` say, for a client that has
just scrolled it there. It doesn't stop a scroll already under way, so send it
once the strip has come to rest.

```json
{"WindowSetApply":[{"focus":42}]}
{"WindowSetApply":[{"focus_in_place":42}]}
```

If the window is on a hidden virtual workspace, `focus_in_place` switches to
that workspace at its saved offset without scrolling to expose the window; on
another display, it activates that display's workspace without scrolling its
strip; in a tabbed column, it brings that tab to the front without scrolling.

The strip is held only for that focus: a click on the window, moving focus
elsewhere, or a later `focus` clears the hold and scrolls as usual. In a batch,
or when several clients send focus operations in the same tick, the last
accepted focus operation wins. Both `focus` and `focus_in_place` are refused if
the window is gone, minimized, or hidden.

## Showing and moving workspaces

The IPC requests `WindowSetApply` and `Apply` can show or move a whole virtual
workspace. Workspaces are numbered from 1.

```json
{"WindowSetApply":[{"view":{"workspace":2,"snap":true,"space":7}}]}
{"WindowSetApply":[{"move_workspace":{"space":7,"workspace":2,"to_space":9,"to_workspace":1}}]}
```

`view` shows a workspace of the active Space, or of native Space `space` on the
display that has it, which then becomes the active display. With `snap` it is
shown at once, whatever `virtual_workspace_animations` says. Both fields are
optional. Viewing a workspace that is already shown on its Space is a no-op.
`view` is refused if the Space does not exist, is not currently shown on its
display, is fullscreen, or if `renumber_workspaces` is enabled and `workspace`
skips past the next number after the last.

`move_workspace` moves a workspace with its windows, stacks and width shares.
Within one Space it reorders the workspaces. To another display's Space it
arrives hidden; if it was the one shown, its old display shows a neighbour, and
moving a Space's sole workspace leaves a fresh empty workspace 1 behind.
Both Spaces must be shown on their displays, neither Space may be fullscreen,
and moving between two native Spaces on the same display is refused.

## Placing a tiled column

The IPC requests `WindowSetApply` and `Apply` can carry a `place` layout operation.
Name any window in the column and give the destination native Space ID, one-based virtual workspace number and zero-based column index.
The JSON shows the structure of the MessagePack request.
The index is measured after lifting the column out of its source and may point just past the last remaining column to append.

```json
{"WindowSetApply":[{"place":{"window":42,"space":7,"workspace":2,"index":0}}]}
```

`index` is optional. Without it the column goes to the end.
With `onto` instead, naming a window of the destination workspace, the window joins that window's column as a stack and adopts its width share. `onto` requires a single window (or a floating window); a multi-window stack is refused (`unstack` a window first).
A floating window is tiled as it is placed; minimized and hidden windows are refused.

The destination must be on the native Space currently shown on its display, and neither source nor destination Space may be fullscreen. A number that names no virtual workspace creates it out of sight. With `renumber_workspaces`, only the number after the last does.
It can be an unselected virtual workspace within that Space.
The source native Space must also be shown on its display.
The operation uses window positioning and refuses requests that would require changing native Spaces on one display.
This operation is available through IPC.
The whole column moves, including its stack or tabs, without switching which workspace is shown; moving the focused window out of an active workspace hands focus to a neighbour (or clears focus if no window remains).
Stale or invalid destinations are skipped (and reported as `Refused` by `Apply`), as with other layout operations.

To move one window out of a stack, send `unstack` before `place` in the same request.
Paneru applies the operations in order.

```json
{"WindowSetApply":[{"unstack":42},{"place":{"window":42,"space":7,"workspace":2,"index":0}}]}
```

If the destination is stale, a successful unstack still takes effect.
A group of native macOS tabs stays together.

## Layout operation results

Send `Apply` with the same operation list as `WindowSetApply` to receive
`Applied` with one result per operation, in request order. For example, the
MessagePack response `{"Applied": ["Applied", {"Refused": "window 42 is gone"}]}`
says the first operation was accepted and the second was skipped. A refusal
does not stop later operations. An empty batch returns an empty list.

The reply reports processing of the batch. Window motion and deferred system
work can continue after it arrives. Subscribe for changes to the shared layout.

Send `"AwaitLayout"` to wait until layout motion is idle (up to two seconds).
Paneru replies with `"LayoutWaitComplete"` both when motion settles and when the
two-second timeout expires.

## Client input

A client that draws its own switcher or overview can take the keys from Paneru
and skip its animations while it is up. Both requests are fire-and-forget, and
give a hold in milliseconds:

```json
{"HoldKeys":1000}
{"InstantMoves":1000}
```

- `HoldKeys` lets key presses that match a binding, and scrolls with the
  `[swipe.scroll]` modifier held, through to the frontmost app.
- `InstantMoves` moves and resizes windows at once instead of animating them.

A hold lasts ten seconds at most, so a client renews it while it is up and it
runs out by itself if the client dies. Sending `0` ends it. There is one hold of
each kind for all clients and the last request sets it, so one client's `0` also
ends another's: they are meant for one overlay at a time.
