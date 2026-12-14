vim.env.RIGGED_ACP_CONFIG = vim.fn.getcwd() .. '/tests/agents.json'
-- Build first with cargo build. Then, from the repository root:
-- RIGGED_BIN="$PWD/target/debug/rigged" nvim --headless -u NONE -l tests/neovim_integration.lua
vim.opt.runtimepath:prepend(vim.fn.getcwd())
vim.cmd('runtime plugin/rigged.lua')
local rigged = require('rigged')
local uv = vim.uv or vim.loop
local binary = vim.env.RIGGED_BIN or (vim.fn.getcwd() .. '/target/debug/rigged')
local checks = 0
local root, database, fixture
local child = vim.env.RIGGED_REOPEN_CHILD == '1'

local function check(value, message)
  assert(value, message)
  checks = checks + 1
end

local function same(left, right, message)
  check(vim.deep_equal(left, right), message .. '\nactual: ' .. vim.inspect(left) .. '\nexpected: ' .. vim.inspect(right))
end

local function await(predicate, message)
  check(vim.wait(10000, predicate, 10), message .. '\nstate: ' .. vim.inspect(rigged.status()))
end

local function configure()
  rigged.setup({ root = root, db = database, binary = binary, agent_id = 'echo' })
end

local function stop()
  local pid = rigged.status().sidecar_pid
  rigged.stop()
  if pid then
    check(
      vim.wait(5000, function()
        return not uv.kill(pid, 0)
      end, 10),
      'sidecar exits and releases its database lock'
    )
  end
end

local function wait_proposal(previous)
  await(function()
    local status = rigged.status()
    return status.latest_proposal ~= nil and status.latest_proposal ~= previous and not status.active_run and not status.starting
  end, 'ACP task produces a completed proposal')
  local status = rigged.status()
  return status.proposals[status.latest_proposal]
end

local function reopen_child()
  root, database = vim.env.RIGGED_TEST_ROOT, vim.env.RIGGED_TEST_DB
  local session, pending_id = vim.env.RIGGED_TEST_SESSION, vim.env.RIGGED_TEST_PENDING
  local path = root .. '/main.rs'
  vim.cmd('edit ' .. vim.fn.fnameescape(path))
  local buf = vim.api.nvim_get_current_buf()
  local before = vim.api.nvim_buf_get_lines(buf, 0, -1, true)
  configure()
  rigged.resume(session)
  await(function()
    local status = rigged.status()
    return status.session_id == session and status.proposals[pending_id] ~= nil
  end, 'fresh editor restores the session and its pending proposal')
  same(vim.api.nvim_buf_get_lines(buf, 0, -1, true), before, 'session resume does not replay edits')
  check(rigged.status().active_run == nil, 'session resume does not restart a completed run')
  rigged.apply(pending_id)
  await(function()
    return rigged.status().proposals[pending_id].status == 'stale'
  end, 'old editor lease is rejected even on explicit apply')
  same(vim.api.nvim_buf_get_lines(buf, 0, -1, true), before, 'old editor proposal cannot mutate the new buffer')
  stop()
end

local function integration()
  check(vim.fn.executable(binary) == 1, 'RIGGED_BIN must name the built sidecar')
  if child then
    reopen_child()
    return
  end
  fixture = vim.fn.tempname()
  root, database = fixture .. '/project', fixture .. '/history.sqlite3'
  vim.fn.mkdir(root, 'p')
  root = uv.fs_realpath(root)
  local path = root .. '/main.rs'
  local disk = { 'fn main() { println!("disk"); }' }
  local unsaved = { 'fn main() { println!("unsaved 사람"); }' }
  local replacement = { 'fn main() {', '    println!("agent 🌍");', '}' }
  vim.fn.writefile(disk, path)
  vim.cmd('edit ' .. vim.fn.fnameescape(path))
  local buf = vim.api.nvim_get_current_buf()
  vim.api.nvim_buf_set_lines(buf, 0, -1, true, unsaved)
  configure()
  for _, command in ipairs({
    'Rigged',
    'RiggedAsk',
    'RiggedSessions',
    'RiggedResume',
    'RiggedReview',
    'RiggedApply',
    'RiggedReject',
    'RiggedCancel',
    'RiggedSearch',
  }) do
    check(vim.fn.exists(':' .. command) == 2, command .. ' is registered')
  end
  rigged.ask(table.concat(replacement, '\n'))
  local first = wait_proposal(nil)
  same(first.base.lines, unsaved, 'the service receives unsaved text rather than disk contents')
  same(first.base.content_hash, vim.fn.sha256(table.concat(unsaved, '\n')), 'Lua and Rust agree on the snapshot hash')
  same(first.replacement_lines, replacement, 'explicit ACP output follows the fixture contract')
  local session = rigged.status().session_id
  local tabs = #vim.api.nvim_list_tabpages()
  rigged.review(first.id)
  await(function()
    return #vim.api.nvim_list_tabpages() == tabs + 1
  end, 'review opens an isolated before/after diff')
  local windows = vim.api.nvim_tabpage_list_wins(0)
  same(#windows, 2, 'review uses two scratch windows')
  for _, win in ipairs(windows) do
    local review_buf = vim.api.nvim_win_get_buf(win)
    check(vim.bo[review_buf].buftype == 'nofile' and not vim.bo[review_buf].modifiable, 'review buffers cannot overwrite source files')
    check(vim.wo[win].diff, 'review window participates in native diff')
  end
  rigged.apply(first.id)
  await(function()
    return rigged.status().proposals[first.id].status == 'applied'
  end, 'application receipt is durably accepted')
  same(vim.api.nvim_buf_get_lines(buf, 0, -1, true), replacement, 'public API applies the reviewed output')
  same(vim.fn.readfile(path), disk, 'public apply keeps the filesystem untouched')
  vim.api.nvim_buf_call(buf, function()
    vim.cmd('undo')
  end)
  same(vim.api.nvim_buf_get_lines(buf, 0, -1, true), unsaved, 'one undo preserves the earlier unsaved human edit')

  rigged.ask('stale proposal text')
  local second = wait_proposal(first.id)
  local human = { 'fn main() { println!("concurrent human"); }' }
  vim.api.nvim_buf_set_lines(buf, 0, -1, true, human)
  rigged.apply(second.id)
  await(function()
    return rigged.status().proposals[second.id].status == 'stale'
  end, 'stale status reaches durable storage')
  same(vim.api.nvim_buf_get_lines(buf, 0, -1, true), human, 'stale proposal preserves concurrent human changes')

  local count = vim.tbl_count(rigged.status().proposals)
  rigged.ask('cancelled proposal text')
  await(function()
    return rigged.status().active_run ~= nil
  end, 'delayed ACP run becomes active')
  local run_id = rigged.status().active_run
  rigged.cancel()
  await(function()
    local run = rigged.status().runs[run_id]
    return run and run.status == 'cancelled'
  end, 'cancellation is acknowledged by the service')
  local unexpected = vim.wait(500, function()
    return vim.tbl_count(rigged.status().proposals) ~= count
  end, 10)
  check(not unexpected, 'cancelled ACP task cannot emit a late proposal')
  same(vim.api.nvim_buf_get_lines(buf, 0, -1, true), human, 'cancellation does not alter the buffer')

  rigged.ask('pending proposal after reopen')
  local pending = wait_proposal(second.id)
  stop()
  configure()
  rigged.resume(session)
  await(function()
    local proposals = rigged.status().proposals
    return rigged.status().session_id == session and proposals[first.id] and proposals[second.id] and proposals[pending.id]
  end, 'session state survives sidecar restart')
  same(rigged.status().proposals[first.id].status, 'applied', 'applied receipt survives restart')
  same(rigged.status().proposals[second.id].status, 'stale', 'stale receipt survives restart')
  same(vim.api.nvim_buf_get_lines(buf, 0, -1, true), human, 'reopening a session never reapplies history')
  rigged.search('pending')
  await(function()
    return rigged.status().last_search ~= nil
  end, 'project memory search is exposed through the public API')
  check(#rigged.status().last_search.event_ids > 0, 'lexical search returns saved evidence IDs')
  stop()

  local result = vim
    .system({ vim.v.progpath, '--headless', '-u', 'NONE', '-l', 'tests/neovim_integration.lua' }, {
      text = true,
      env = {
        RIGGED_BIN = binary,
        RIGGED_REOPEN_CHILD = '1',
        RIGGED_TEST_ROOT = root,
        RIGGED_TEST_DB = database,
        RIGGED_TEST_SESSION = session,
        RIGGED_TEST_PENDING = pending.id,
      },
    })
    :wait(15000)
  check(result.code == 0, 'fresh-editor recovery checks pass:\n' .. (result.stdout or '') .. (result.stderr or ''))
  same(vim.fn.readfile(path), disk, 'all integration operations leave source disk contents unchanged')
end

local ok, err = xpcall(integration, debug.traceback)
rigged.stop()
if fixture then
  vim.fn.delete(fixture, 'rf')
end
if not ok then
  io.stderr:write(err .. '\n')
  vim.cmd('cquit 1')
else
  print(('Rigged frontend/service checks passed: %d%s'):format(checks, child and ' (fresh editor)' or ''))
  vim.cmd('qa!')
end
