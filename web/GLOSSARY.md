# Nebula Home

The web workspace, API, and `nh` CLI that coordinate projects, hosts, bots, and agent trees across machines.

## Language

**Bot**: a named teammate with a job, instructions and its own workspace. It works when messaged or when one of its Automations fires, and can use a browser.
_Avoid_: teammate, assistant, agent (an agent is the session a Bot runs in)

**Automation**: a prompt a Bot runs on its own on a schedule; its result lands in the Bot's chat.
_Avoid_: task, cron, job

**Main Agent**: a top-level agent session (Universal chat, feature orchestrator, or Bot session) that inspects cross-host topology and spawns or steers other agents through `nh`.
_Avoid_: primary agent, root chat

**Subagent**: an agent spawned by another agent and linked to its parent in the Home lineage tree, regardless of project, worktree, or host.
_Avoid_: child session, worker tab

**Host**: a machine running a Nebula daemon (local server, `leaseweb`, or a laptop) where projects are anchored and agents run.
_Avoid_: machine, node, server

**Popout Chat**: the floating `⌘K` chat overlay accessible over any page without leaving the current view.
_Avoid_: quick modal, command chat
