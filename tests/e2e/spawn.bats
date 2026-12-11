#!/usr/bin/env bats
# Tests the clat spawn → worktree → tmux pipeline glue.
# Requires: clat, tmux, git, sqlite3 (all provided by nix)
#
# Isolation: a tmux wrapper forces ALL tmux commands (including those
# inside clat) through a dedicated -L socket, so the user's real
# tmux session is never touched.
#
# NOTE: These tests use a mock `sleep infinity` binary in place of
# the real claude CLI.  This validates that settings.local.json is
# assembled correctly (format, keys, content) but cannot confirm
# that Claude Code actually reads and honours the permissions at
# runtime.  To add a live-CLI smoke test you would need:
#   1. `claude` on PATH with a valid API key
#   2. A prompt like "Run: echo ok" with `--allowedTools Bash`
#   3. Assert the command ran without a PermissionRequest hook firing
# That requires API access so it is left out of the default suite.

setup() {
    TEST_DIR="$(mktemp -d)"
    TMUX_SOCKET="cc-e2e-$$"

    # Resolve real tmux before we shadow it
    REAL_TMUX="$(command -v tmux)"

    # --- tmux wrapper: forces -L $TMUX_SOCKET on every call ---
    mkdir -p "$TEST_DIR/bin"
    cat > "$TEST_DIR/bin/tmux" <<WRAPPER
#!/bin/bash
exec "$REAL_TMUX" -L "$TMUX_SOCKET" "\$@"
WRAPPER
    chmod +x "$TEST_DIR/bin/tmux"

    # Mock claude and agy binaries (spawn_agent resolves them via `which`)
    printf '#!/bin/bash\nexec sleep infinity\n' > "$TEST_DIR/bin/claude"
    chmod +x "$TEST_DIR/bin/claude"
    printf '#!/bin/bash\nexec sleep infinity\n' > "$TEST_DIR/bin/agy"
    chmod +x "$TEST_DIR/bin/agy"

    # Wrapper + mock must come first in PATH
    export PATH="$TEST_DIR/bin:$PATH"

    # Clean slate: kill leftover server from a crashed previous test
    unset TMUX
    tmux kill-server 2>/dev/null || true
    tmux new-session -d -s test -x 200 -y 50

    # clat checks TMUX to verify it's inside tmux — value doesn't matter
    # because the wrapper handles server targeting via -L
    export TMUX="isolated,0,0"

    # --- Minimal project structure (needed by find_project_root) ---
    PROJECT_DIR="$TEST_DIR/project"
    mkdir -p "$PROJECT_DIR/skills" "$PROJECT_DIR/data"

    cat > "$PROJECT_DIR/Cargo.toml" << 'TOML'
[package]
name = "test-project"
version = "0.1.0"
edition = "2021"
TOML

    cat > "$PROJECT_DIR/skills/noop.toml" << 'TOML'
[skill]
name = "noop"
description = "test"
params = []

[agent]
allowed_tools = ["Bash"]

[template]
prompt = "Say 'Task complete.' and nothing else."
TOML

    # .claude dir with hooks (spawn copies this into worktrees)
    mkdir -p "$PROJECT_DIR/.claude/hooks"
    cat > "$PROJECT_DIR/.claude/settings.local.json" << 'JSON'
{"hooks":{"PreToolUse":[{"matcher":".*","hooks":[{"type":"command","command":"clat agent permission-gate"}]}]}}
JSON

    # Git repo (needed for worktree creation)
    git -C "$PROJECT_DIR" init -q
    git -C "$PROJECT_DIR" -c user.name="Test" -c user.email="test@test.com" add -A
    git -C "$PROJECT_DIR" -c user.name="Test" -c user.email="test@test.com" commit -q -m "init"
}

teardown() {
    tmux kill-server 2>/dev/null || true
    rm -rf "$TEST_DIR"
}

find_worktree() {
    find "$PROJECT_DIR/.claude/worktrees" -maxdepth 1 -name "$1-*" -type d | head -1
}

task_field() {
    sqlite3 "$PROJECT_DIR/data/cc.db" "SELECT $1 FROM tasks WHERE name='$2' LIMIT 1"
}

# --- spawn glue ---

@test "spawn creates worktree and git branch" {
    cd "$PROJECT_DIR"
    run clat spawn --repo . wt-test --skill noop
    echo "$output"
    [ "$status" -eq 0 ]
    [[ "$output" == *"Spawned task wt-test"* ]]

    local worktree
    worktree=$(find_worktree wt-test)
    [ -n "$worktree" ]

    local branch="task/$(basename "$worktree")"
    git -C "$PROJECT_DIR" branch --list "$branch" | grep -q "task/"
}

@test "spawn copies .claude hooks into worktree" {
    cd "$PROJECT_DIR"
    clat spawn --repo . sym-test --skill noop

    local worktree
    worktree=$(find_worktree sym-test)
    # .claude is a real directory (not symlink) with hooks settings copied
    [ -d "$worktree/.claude" ]
    ! [ -L "$worktree/.claude" ]
    [ -f "$worktree/.claude/settings.local.json" ]
    grep -q '"hooks"' "$worktree/.claude/settings.local.json"
}

@test "spawn writes permissions.allow with base and skill tools" {
    cd "$PROJECT_DIR"
    clat spawn --repo . perm-test --skill noop

    local worktree
    worktree=$(find_worktree perm-test)
    [ -f "$worktree/.claude/settings.local.json" ]

    local settings
    settings=$(cat "$worktree/.claude/settings.local.json")

    # Must use permissions.allow (not allowedTools) — Claude Code reads this key
    echo "$settings" | jq -e '.permissions.allow' > /dev/null
    ! echo "$settings" | jq -e '.allowedTools' > /dev/null 2>&1

    # Skill-level tool (noop skill declares allowed_tools = ["Bash"])
    echo "$settings" | jq -e '.permissions.allow | index("Bash")' > /dev/null

    # Base Bash-pattern tools for common dev operations.
    # Nix is allowed via the broad `Bash(nix:*)` pattern (covers `nix develop`,
    # `nix flake check`, etc.) — narrower per-subcommand entries would be a
    # regression in agent ergonomics.
    echo "$settings" | jq -e '.permissions.allow | index("Bash(nix:*)")' > /dev/null
    echo "$settings" | jq -e '.permissions.allow | index("Bash(cargo fmt:*)")' > /dev/null
    echo "$settings" | jq -e '.permissions.allow | index("Bash(git commit:*)")' > /dev/null
}

@test "spawn creates tmux window with 3 panes" {
    cd "$PROJECT_DIR"
    clat spawn --repo . pane-test --skill noop

    tmux list-windows -F '#{window_name}' | grep -q 'cc:pane-test'

    local window_id
    window_id=$(tmux list-windows -F '#{window_id} #{window_name}' | awk '/cc:pane-test/ {print $1}')
    local pane_count
    pane_count=$(tmux list-panes -t "$window_id" | wc -l | tr -d ' ')
    [ "$pane_count" -eq 3 ]
}

# --- list / complete / goto ---

@test "list shows spawned task as running" {
    cd "$PROJECT_DIR"
    clat spawn --repo . list-test --skill noop

    run clat list
    [ "$status" -eq 0 ]
    [[ "$output" == *"list-test"* ]]
    [[ "$output" == *"noop"* ]]
    [[ "$output" == *"running"* ]]
}

@test "complete marks task as completed" {
    cd "$PROJECT_DIR"
    clat spawn --repo . done-test --skill noop

    local task_id
    task_id=$(task_field id done-test)

    run clat agent complete "$task_id" 0
    [ "$status" -eq 0 ]

    [ "$(task_field status done-test)" = "completed" ]
}

@test "complete with nonzero exit marks task as failed" {
    cd "$PROJECT_DIR"
    clat spawn --repo . fail-test --skill noop

    local task_id
    task_id=$(task_field id fail-test)

    run clat agent complete "$task_id" 1
    [ "$status" -eq 0 ]

    [ "$(task_field status fail-test)" = "failed" ]
}

@test "goto switches to task window" {
    cd "$PROJECT_DIR"
    clat spawn --repo . goto-test --skill noop

    local short_id
    short_id=$(task_field "substr(id, 1, 8)" goto-test)

    run clat goto "$short_id"
    [ "$status" -eq 0 ]

    local active_window
    active_window=$(tmux display-message -t test -p '#{window_name}')
    [ "$active_window" = "cc:goto-test" ]
}

# --- permission roundtrip through TUI (socket-based) ---

@test "permission roundtrip through TUI" {
    cd "$PROJECT_DIR"

    # Canonicalize TMPDIR so socket glob matches
    export TMPDIR
    TMPDIR="$(cd "$TEST_DIR" && pwd -P)"

    # Remember the initial pane (where we'll run the dashboard)
    local dash_pane
    dash_pane=$(tmux display-message -t test -p '#{pane_id}')

    clat spawn --repo . perm-rt --skill noop

    local worktree
    worktree=$(find_worktree perm-rt)
    [ -n "$worktree" ]

    # Switch back to original window/pane and start dashboard via script
    # (avoids tmux send-keys length limits with long nix PATH)
    local clat_bin
    clat_bin=$(command -v clat)
    cat > "$TEST_DIR/run-dash.sh" <<DASHSCRIPT
#!/bin/bash
cd '$PROJECT_DIR'
export TMPDIR='$TMPDIR'
export PATH='$PATH'
exec '$clat_bin' dash 2>'$TEST_DIR/dash-stderr'
DASHSCRIPT
    chmod +x "$TEST_DIR/run-dash.sh"
    tmux select-window -t test:0
    tmux send-keys -t "$dash_pane" "'$TEST_DIR/run-dash.sh'" Enter

    # Wait for the fixed-path permission socket to appear
    local sock="/tmp/cc-permissions.sock"
    local found_sock=false
    for i in $(seq 1 40); do
        [ -S "$sock" ] && { found_sock=true; break; }
        sleep 0.5
    done

    if [ "$found_sock" != true ]; then
        echo "Socket not found at: $sock" >&2
        echo "Dashboard stderr:" >&2
        cat "$TEST_DIR/dash-stderr" 2>/dev/null >&2 || true
        echo "Dashboard pane:" >&2
        tmux capture-pane -t "$dash_pane" -p >&2 || true
    fi
    [ "$found_sock" = true ]

    # Wait until the dashboard has refreshed its task mapping.  The socket is
    # created before the first task refresh, but permission CWD routing needs
    # the task worktree map to be populated.
    local found_task=false
    for i in $(seq 1 40); do
        local capture
        capture=$(tmux capture-pane -t "$dash_pane" -p)
        if echo "$capture" | grep -q "perm-rt"; then
            found_task=true
            break
        fi
        sleep 0.5
    done
    [ "$found_task" = true ]

    # Pipe request JSON to gate in background — it connects to socket
    local req_json
    req_json=$(cat <<REQJSON
{"tool_name":"WebFetch","tool_input":{"url":"https://example.com","prompt":"summarize"},"cwd":"$worktree"}
REQJSON
    )
    printf '%s' "$req_json" | CC_PERM_SOCKET="$sock" clat agent permission-gate > "$TEST_DIR/gate-stdout" &
    local gate_pid=$!

    # Poll until TUI shows the permission indicator in the task list
    local found=false
    for i in $(seq 1 20); do
        local capture
        capture=$(tmux capture-pane -t "$dash_pane" -p)
        if echo "$capture" | grep -q "! WebFetch"; then
            found=true
            break
        fi
        sleep 0.5
    done

    [ "$found" = true ]

    # Ctrl+P navigates to the task with pending permission (opens detail view)
    tmux send-keys -t "$dash_pane" C-p
    sleep 0.5

    # Approve via Ctrl+Y (requires detail view to be open)
    tmux send-keys -t "$dash_pane" C-y
    sleep 1

    # Gate process should have received response
    wait "$gate_pid"
    grep -q '"allow"' "$TEST_DIR/gate-stdout"

    # Quit TUI
    tmux send-keys -t "$dash_pane" Escape
    sleep 0.3
    tmux send-keys -t "$dash_pane" q
}

# --- send message to agent via CLI ---

@test "send message to agent via clat send" {
    # Replace mock claude with cat (echoes stdin to pane)
    printf '#!/bin/bash\nexec cat\n' > "$TEST_DIR/bin/claude"
    chmod +x "$TEST_DIR/bin/claude"

    cd "$PROJECT_DIR"
    clat spawn --repo . msg-test --skill noop

    local short_id
    short_id=$(task_field "substr(id, 1, 8)" msg-test)

    local tmux_pane
    tmux_pane=$(task_field tmux_pane msg-test)
    [ -n "$tmux_pane" ]

    run clat send "$short_id" "hello from dashboard"
    echo "$output"
    [ "$status" -eq 0 ]
    [[ "$output" == *"Sent message to msg-test"* ]]

    # Give cat time to echo
    sleep 0.5

    # Capture the agent's pane and verify message appears
    local capture
    capture=$(tmux capture-pane -t "$tmux_pane" -p)
    echo "$capture"
    echo "$capture" | grep -q "hello from dashboard"
}

# --- close lifecycle ---

@test "close marks task as closed and kills tmux window" {
    cd "$PROJECT_DIR"
    clat spawn --repo . close-test --skill noop

    local short_id
    short_id=$(task_field "substr(id, 1, 8)" close-test)

    local window_id
    window_id=$(task_field tmux_window close-test)

    # Window exists before close
    tmux list-windows -F '#{window_id}' | grep -q "$window_id"

    run clat close "$short_id"
    echo "$output"
    [ "$status" -eq 0 ]
    [[ "$output" == *"Closed task close-test"* ]]

    [ "$(task_field status close-test)" = "closed" ]

    # Window should be gone
    ! tmux list-windows -F '#{window_id}' | grep -q "$window_id"
}

@test "close rejects already completed task" {
    cd "$PROJECT_DIR"
    clat spawn --repo . close-done --skill noop

    local task_id
    task_id=$(task_field id close-done)
    clat agent complete "$task_id" 0

    local short_id
    short_id=$(task_field "substr(id, 1, 8)" close-done)

    run clat close "$short_id"
    [ "$status" -ne 0 ]
    [[ "$output" == *"not 'running'"* ]]
}

@test "list shows active by default, --all shows history" {
    cd "$PROJECT_DIR"
    clat spawn --repo . active-one --skill noop
    clat spawn --repo . active-two --skill noop

    local task_id
    task_id=$(task_field id active-two)
    clat agent complete "$task_id" 0

    # Default list should only show active (running) tasks
    run clat list
    echo "$output"
    [ "$status" -eq 0 ]
    [[ "$output" == *"active-one"* ]]
    [[ "$output" != *"active-two"* ]]

    # --all shows everything
    run clat list --all
    echo "$output"
    [ "$status" -eq 0 ]
    [[ "$output" == *"active-one"* ]]
    [[ "$output" == *"active-two"* ]]
}

# --- agent chat history / log ---

@test "spawn records initial prompt in log" {
    cd "$PROJECT_DIR"
    clat spawn --repo . log-init --skill noop

    local short_id
    short_id=$(task_field "substr(id, 1, 8)" log-init)

    run clat log "$short_id"
    echo "$output"
    [ "$status" -eq 0 ]
    [[ "$output" == *"PROMPT:"* ]]
    [[ "$output" == *"Task complete"* ]]
}

@test "send records message and log shows it" {
    # Replace mock claude with cat (echoes stdin to pane)
    printf '#!/bin/bash\nexec cat\n' > "$TEST_DIR/bin/claude"
    chmod +x "$TEST_DIR/bin/claude"

    cd "$PROJECT_DIR"
    clat spawn --repo . log-send --skill noop

    local short_id
    short_id=$(task_field "substr(id, 1, 8)" log-send)

    clat send "$short_id" "first message"
    clat send "$short_id" "second message"

    run clat log "$short_id"
    echo "$output"
    [ "$status" -eq 0 ]
    [[ "$output" == *"PROMPT:"* ]]
    [[ "$output" == *"YOU:"* ]]
    [[ "$output" == *"first message"* ]]
    [[ "$output" == *"second message"* ]]
}

# --- agy harness spawn glue ---

@test "spawn with --harness agy writes .agents config and launches agy" {
    cd "$PROJECT_DIR"
    run clat spawn --repo . --harness agy agy-test --skill noop
    echo "$output"
    [ "$status" -eq 0 ]
    [[ "$output" == *"Spawned task agy-test"* ]]

    local worktree
    worktree=$(find_worktree agy-test)
    [ -n "$worktree" ]
    [ -d "$worktree/.agents" ]
    [ -f "$worktree/.agents/hooks.json" ]
    [ -x "$worktree/.agents/hooks/pre-tool-use.sh" ]
    [ -x "$worktree/.agents/hooks/session-start.sh" ]
    jq -e '.["clat-dashboard"].PreToolUse[0].hooks[0].timeout == 150' "$worktree/.agents/hooks.json" > /dev/null
    local hook_resp
    hook_resp=$(env -u CC_PERM_SOCKET "$worktree/.agents/hooks/pre-tool-use.sh" <<< '{"cwd":"/tmp","toolCall":{"id":"c1","name":"run_command"}}')
    [ "$hook_resp" = '{"decision":"allow"}' ]
    [ -f "$worktree/.agents/session-settings.json" ]
    [ -f "$worktree/.agents/policy.json" ]
    [ -x "$worktree/.agents/launch.sh" ]

    # Session settings should trust the worktree and disable altScreenMode
    jq -e '.altScreenMode == "never"' "$worktree/.agents/session-settings.json" > /dev/null
    jq -e '.trustedWorkspaces | length >= 1' "$worktree/.agents/session-settings.json" > /dev/null

    # Launch script should invoke agy with --settings and -i and pin CLAT_HARNESS=agy
    grep -q 'agy' "$worktree/.agents/launch.sh"
    grep -q 'export CLAT_HARNESS=agy' "$worktree/.agents/launch.sh"
    grep -q -- '--settings .agents/session-settings.json' "$worktree/.agents/launch.sh"
    grep -q -- '-i ' "$worktree/.agents/launch.sh"

    # Side-by-side isolation: agy tasks live in data-agy/cc.db and are invisible to claude list
    [ -f "$PROJECT_DIR/data-agy/cc.db" ]
    run clat --harness agy list
    [ "$status" -eq 0 ]
    [[ "$output" == *"agy-test"* ]]

    run clat list
    [ "$status" -eq 0 ]
    [[ "$output" != *"agy-test"* ]]
}
