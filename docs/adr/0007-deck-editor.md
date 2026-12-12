# ADR 0007: A deck editor with an action list, edits that save themselves, and Settings by section

- Status: accepted
- Date: 2026-12-08
- Amended 2026-12-11 for action assignments, per-key options in Settings
  and Back navigation (#106).
- Amended 2026-12-12 for navigation between numbered keys and Settings.
- Amends: ADR 0002 decision 5 (Save) and decision 6 (when the window
  checks for changes made elsewhere), ADR 0005 decision 3 (the Settings
  screen's layout, and an address that waits for Save), ADR 0006
  decision 6 (plugin-wide settings that wait for Save), ADR 0004
  decision 5 (the window's Quit button, now off macOS only).

## Context

Since T3 Code became a plugin (ADR 0006, step 5), every key with a face is
a plugin key. The window still shows the editor it had when keys were
built-in types, and it has grown around that:

- **The key panel is in the wrong order.** For a selected key it shows the
  action's name, its description, and "When you press it", which for every
  plugin key says "Pressing it tells <plugin>, which decides what happens."
  Then come the key's settings. "Key type" comes last.
- **"Key type" no longer chooses anything.** It offers two pills, Empty and
  Plugin, and every working key is Plugin. Choosing an action means picking
  Plugin and then scrolling the panel to a list of every installed plugin's
  actions. There is no list of actions to browse, and no way to move a key.
- **One Settings screen holds three kinds of setting.** It replaces the deck
  with one long column: Startup, Stream Deck, a section for each plugin with
  plugin-wide settings (shown whether or not any key uses that plugin), the
  Plugins list and the installer. A key's panel sends you there with a
  "<Plugin> settings" button that scrolls to the section.
- **Save is a file editor's button.** Under the deck sit Save and the deck
  file's path. Edits show on the Stream Deck at once but stay unsaved until
  Save, and switches are written without it, so the window has two ways of
  saving. "Quit BareDeck" is a title-bar button with the same weight as
  Settings, although ⌘Q, the app menu and the icon's menu all quit.

Measured against what people already know:

- **Elgato's Stream Deck app**, which OpenDeck copies: the deck in the
  middle, a list of every plugin's actions grouped by plugin on the right,
  dragged onto a key, and under the deck the selected key's own settings.
  Changes apply and are kept at once; there is no Save.
- **Bitfocus Companion** separates connections from buttons. Each
  integration (a mixer, a switcher, a server) is set up once, as a
  connection with its own status and settings; a button names the action
  and only the options that belong to that one button.

BareDeck already has both halves of that model: a key's `settings` and a
plugin's `[plugins."<uuid>"]` table (ADR 0006 decision 4). The window does
not show them that way.

## Decision

1. **The deck screen has three parts: the deck, the selected key, and the
   action list.**
   - The deck stays where it is, in the middle column, and its position
     never depends on what the other parts show. The editor numbers the
     keys 1–15 in reading order outside their faces and highlights the
     selected number and border. The Stream Deck images stay unchanged.
   - **Under the deck, the selected key.** In this order: "Key <n>"; the
     action's name and its plugin's name; one line of what it shows (the
     manifest's tooltip); the key's own settings (ADR 0006 decision 6, as
     now); and Clear key, which makes it `empty`. "When you press it" goes,
     except where it says something: a missing plugin's key ("does nothing
     until its plugin is installed"). An empty key says to pick an action
     on the right or drag one onto it. With no key selected, the area says
     to click a key. The area scrolls by itself.
   - **On the right, the action list**: every installed plugin's key
     actions (`for_keys`), grouped by plugin, read as the key panel's list
     is read today (ADR 0006 decision 1). Each group's heading carries the
     plugin's name, a dot for its condition when the deck runs it (running,
     starting, not running, can't run, from `deck::State::in_use`), and a
     Settings link to that plugin's Settings section when it has one. A
     plugin that can't run shows its reason and its actions disabled. With
     no plugins installed, the list says where the folder is and links to
     Settings' installer.
   - Each action lists the numbers of all keys that use it in the layout
     shown, or “Unused”. Clicking a number selects that key without assigning
     an action, even on a read-only deck. The highlight follows the selected
     key and the dot still describes the plugin's health.
   - **Putting an action on a key**: with a key selected, click an action;
     or drag an action onto any key. The key starts with no settings, as
     choosing an action does today. Dragging one key onto another swaps
     the two, settings and all.
   - The "Key type" picker and its Empty and Plugin pills go.
   - A read-only deck (ADR 0002 decision 9) keeps its banner, shows the
     list, and accepts no clicks, drags or drops that would change it.

2. **Edits save themselves.** Each finished edit is written to deck.toml at
   once, through the same path Save uses today (`DeckFile::save`: in place
   with `toml_edit`, keeping comments, through writable links, refused when
   the file changed on disk). There is no Save button.
   - A click, a drop, a switch or Clear key is finished when it happens.
   - The brightness slider shows on the deck while it is dragged and is
     written when the mouse is released.
   - A text field is finished on Return, or when you leave its key, its
     Settings section, Settings or the window. Clicking elsewhere in the
     window does not finish it, and the field says it is not saved yet.
     Focus loss would not be a safe signal: GPUI reports it when the window
     only deactivates (another app takes it), misses it on the click that
     brings the window back, and on Linux a window brought back from the
     tray is a new window, which looks like one. Until it is finished the
     typed value is shown in the field only: it reaches neither the
     file nor the deck nor a plugin. This keeps what ADR 0005 decision 3
     and ADR 0006 decision 6 protect: a server address half typed is
     another server, which would be sent a token or key. A value the field
     refuses (a number out of range) shows its reason under the field and
     is not written.
   - A write that finds deck.toml changed elsewhere writes nothing and
     shows the existing notice with "Reload from file", which discards
     this window's unwritten edit and shows the file. Any other failure is
     shown with its reason, and the edit stays shown until the next write
     or a reload.
   - Because nothing waits for Save, the window reloads a file changed
     elsewhere whenever it has no unwritten edit (ADR 0002 decision 6), not
     only when it becomes active again.
   - The deck file's path moves to Settings, General.

3. **Settings is one screen with a section list.** The ⌘, shortcut and the
   title bar's Settings button open it in the same window (ADR 0004 keeps
   one window). They open the selected key's installed plugin and bring the
   highlighted key into view, or open General if there is no match.
   Done, the mouse Back button and ⌘[ on Mac all finish edits
   and return to the deck. A list on the left names the
   sections; one section shows at a time:
   - **General** shows the host and editor's separate memory and CPU use
     together with the plugins the deck uses (ADR 0006 decision 11, #104).
     Each plugin's row opens its section. The login and icon switches and
     the deck file's path
     follow the readings.
   - **Stream Deck**: brightness.
   - **One section per installed plugin**, like a Companion connection:
     whether the deck runs it and what it costs (with Restart), or that no
     key uses it; its plugin-wide settings (`baredeck.json`'s `plugin`
     fields, or read-only, as now); and Update when it has a source. The
     action list's Settings link opens this section. Each assigned key's
     number and action name link back to that key on the deck, including
     actions without settings. Choices and switches appear under the link.
     For example, two System Monitor Overview keys can start on different
     views. These controls edit the same key settings as the inspector.
     Text, number and file drafts for a key stay in the inspector.
   - **Install a plugin**: the GitHub installer, as it is.
   The title bar keeps only Settings or Done. On macOS, Quit leaves it
   (⌘Q, the app menu and the icon's menu stay); elsewhere there is no
   app menu or ⌘Q and a desktop may show no tray icon, so the title bar
   keeps Quit there (ADR 0004 decision 5). The status line at the bottom
   stays the one place for the deck's and the Stream Deck's state.

4. **deck.toml is still the whole configuration.** Nothing here adds a
   setting or a file: every control writes a field a person can also edit
   by hand (ADR 0002 decision 1), and plugin state stays in its own file
   (ADR 0006 decision 4).

## Consequences

- Changing a key takes one click or one drag, and its settings sit under
  the deck next to it.
- Every change reaches deck.toml at once. A deck kept in Git shows each
  change as a diff, as before, but there is no batch of edits to save or
  abandon together. Typing never writes.
- Swapping two keys moves their deck.toml settings with them. What a plugin
  stored for a key itself (`setSettings`) stays with the slot, as it does
  when keys are moved by hand (ADR 0006 decision 4).
- A plugin's settings are reachable before any key uses it, in its own
  section, instead of in a column with every other plugin's.
- The window's tests that pressed Save now check that the edit itself wrote
  the file.
