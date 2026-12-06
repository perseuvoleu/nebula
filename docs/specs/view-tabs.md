# View tabs

A bar on the top row, right of the PROJECTS column, holds one tab per view of the selected
project. Every launch opens on CODE; a click on another tab switches everything right of PROJECTS
to that view. PROJECTS stays on every tab, so picking a project shows that project's view.

| Tab | Status |
|---|---|
| CODE | Today's screen: projects, worktrees, sessions, terminal pane. Default on every launch. |
| RAG | The project's `nebula rag` notes (notes, observations, checks of its RAG app), newest first; the selected note's text on the right. Read with `nebula rag note list --json` in the project's checkout, so the app comes from its git origin; `shared` is left out. Reopening the tab refreshes. |
| DECISIONS | Empty view ("No decisions yet for <project>"). Its content is not designed yet. |

More tabs will follow.

## Shipped (2026-11-13)

- `ViewTab` in `crates/nebula-tui/src/app.rs`: the list of tabs, their order and labels. A new tab
  is one variant there plus its draw arm in `ui::draw`.
- `app.view_tab` is not saved in `ui_state`, so a restart lands on CODE.
- The bar sits on the panels' blank top-padding row, so the header rules stay aligned.
- Leaving CODE moves focus to PROJECTS, so typing never reaches a hidden panel or session.

## Planned

- A CLI for agents per tab: an agent can create, store and read the items of a tab (for
  DECISIONS: decisions), so the tab shows what agents recorded. The storage (daemon-side, like
  notes and todos) and the command shape (`nebula decision …` or a generic `nebula tab <tab> …`)
  are open decisions.
- Keyboard switching between tabs, and keys to walk the RAG list (mouse and wheel only today).
- RAG for remote (`@host`) projects and for checkouts without a git origin (both show a message).
