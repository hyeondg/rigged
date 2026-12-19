vim.env.TEAMMATES_ACP_CONFIG = vim.fn.getcwd() .. '/tests/agents.json'
vim.opt.runtimepath:prepend(vim.fn.getcwd())
vim.cmd('runtime plugin/teammates.lua')
local teammates = require('teammates')
local text = require('teammates.text')
local uv = vim.uv or vim.loop
local binary = vim.env.TEAMMATES_BIN or 'target/debug/teammates'
local jobs = vim.env.TEAMMATES_AUTOMATION_BIN or 'target/debug/teammates-automation'
local checks = 0
local child = vim.env.TEAMMATES_REOPEN_CHILD == '1'
local root = child and vim.env.TEAMMATES_TEST_ROOT or vim.fn.tempname()
if not child then
  assert(vim.fn.mkdir(root, 'p', 448) == 1)
  root = uv.fs_realpath(root)
end
local database = root .. '/state'
local options = { root = root, socket = root .. '/workspace', automation_socket = root .. '/jobs', outbox_dir = root .. '/pending', agent_id = 'echo' }
local owner, automation

local function check(value, message)
  assert(value, message)
  checks = checks + 1
end

local function same(left, right, message)
  check(vim.deep_equal(left, right), message .. '\nactual: ' .. vim.inspect(left) .. '\nexpected: ' .. vim.inspect(right))
end

local function await(predicate, message)
  check(vim.wait(10000, predicate, 10), message .. '\nstate: ' .. vim.inspect(teammates.status()))
end

local function request(method, params)
  local done, result, err
  teammates.request(method, params, function(failure, value)
    err, result, done = failure, value, true
  end)
  await(function()
    return done
  end, method)
  assert(not err, vim.inspect(err))
  return result
end

local function scope(run)
  return { thread_id = run.thread_id, run_id = run.run_id }
end

local function preview(buf)
  vim.api.nvim_set_current_win(vim.fn.bufwinid(buf))
  vim.cmd('TeammatesReviewIntegration')
  await(function()
    return vim.api.nvim_buf_get_name(0):match('/verified$')
  end, 'verified child diff')
  local windows = vim.api.nvim_tabpage_list_wins(0)
  same(#windows, 2, 'two diff panes')
  for _, win in ipairs(windows) do
    local pane = vim.api.nvim_win_get_buf(win)
    check(vim.bo[pane].buftype == 'nofile' and not vim.bo[pane].modifiable and vim.wo[win].diff, 'read-only diff pane')
  end
end

local function decide(action)
  local select = vim.ui.select
  vim.ui.select = function(items, _, choose)
    choose(items[2], 2)
  end
  vim.cmd('Teammates' .. action .. 'Integration')
  vim.ui.select = select
end

local function integration()
  local path = root .. '/main.rs'
  local disk = { 'fn main() { println!("disk"); }' }
  local unsaved = 'fn main() { println!("unsaved 사람"); }\n'
  local replacement = 'fn main() {\n    println!("agent 🌍");\n}\n'
  if not child then
    vim.fn.writefile(disk, path)
    owner = vim.system({ binary, 'serve', '--db', database, '--root', root, '--socket', options.socket })
    await(function()
      return uv.fs_stat(options.socket) ~= nil
    end, 'workspace socket')
    automation = vim.system({ jobs, '--db', database, '--root', root, '--workspace-socket', options.socket, '--socket', options.automation_socket })
    await(function()
      return uv.fs_stat(options.automation_socket) ~= nil
    end, 'automation socket')
  end
  vim.cmd('edit ' .. vim.fn.fnameescape(path))
  local buf = vim.api.nvim_get_current_buf()
  if not child then
    vim.api.nvim_buf_set_lines(buf, 0, -1, true, { unsaved:sub(1, -2) })
  end
  teammates.setup(options)
  teammates.attach()
  await(function()
    local ws = teammates.status().workspace
    local entry = ws.documents[buf]
    return teammates.status().ready and ws.queued == 0 and entry and entry.document_id
  end, 'editor connected')
  local entry = teammates.status().workspace.documents[buf]
  local target = { thread_id = request('thread.read', {}).thread_id, file_id = entry.document_id }
  if child then
    local saved = vim.json.decode(vim.env.TEAMMATES_TEST_SCOPE)
    local pending = request('jobs.get', saved)
    same(pending.status, 'completed', 'fresh editor restores the completed task')
    local inbox = request('integration.list', target).items
    same(#inbox, 1, 'exactly one pending draft')
    same(inbox[1].proposal_id, pending.draft.id, 'draft identity survives reconnect')
    local count = 0
    for _, event in ipairs(request('jobs.events', saved).events) do
      if event.kind == 'acp.prompt_accepted' then
        count = count + 1
      end
    end
    same(count, 1, 'reopen does not repeat the prompt')
    preview(buf)
    decide('Reject')
    same(#request('integration.list', target).items, 0, 'rejected draft leaves the inbox')
    same(request('jobs.get', saved).draft.status, 'rejected', 'rejection recorded')
    same(vim.fn.readfile(path), disk, 'recovery leaves disk unchanged')
    return
  end

  teammates.ask(replacement)
  await(function()
    for _, run in pairs(teammates.status().runs) do
      if run.status == 'completed' and run.draft then
        return true
      end
    end
  end, 'completed selection draft')
  local _, first = next(teammates.status().runs)
  same(table.concat(first.draft.base.lines, '\n'), unsaved, 'snapshot contains unsaved Unicode text')
  same(table.concat(first.draft.replacement_lines, '\n'), replacement, 'draft preserves final newline')
  same(text.from_buffer(buf), unsaved, 'review required before integration')
  preview(buf)
  same(text.from_buffer(vim.api.nvim_get_current_buf()), replacement, 'verified text matches the draft')
  decide('Approve')
  await(function()
    return text.from_buffer(buf) == replacement
  end, 'approval updates the parent')
  same(request('jobs.get', scope(first)).draft.status, 'applied', 'durable approval')
  vim.cmd('tabclose')
  vim.api.nvim_set_current_win(vim.fn.bufwinid(buf))
  same(vim.fn.readfile(path), disk, 'review leaves the file untouched')

  teammates.ask('cancelled proposal')
  await(function()
    return teammates.status().active_run ~= nil
  end, 'active ACP run')
  local id = teammates.status().active_run
  teammates.cancel(id)
  await(function()
    return teammates.status().runs[id].status == 'cancelled'
  end, 'cancel acknowledged')
  check(not vim.wait(500, function()
    return teammates.status().runs[id].draft ~= nil
  end, 10), 'no late draft')
  same(#request('integration.list', target).items, 0, 'cancelled work cannot enter review')

  vim.api.nvim_set_current_win(vim.fn.bufwinid(buf))
  teammates.comment('@teammates Please revise this function.', { line1 = 1, line2 = 1 })
  await(function()
    for _, task in pairs(teammates.status().tasks) do
      if task.status == 'completed' and task.has_draft then
        return true
      end
    end
  end, 'mention dispatches a review assignment')
  local tasks = request('jobs.assignments', {}).tasks
  same(#tasks, 1, 'one assignment')
  local pending = tasks[1]
  same(pending.mode, 'review', 'mention requires human review')
  local ui = require('teammates.ui')
  local report = ui.error
  local denial
  ui.error = function(message)
    denial = message
  end
  teammates.assign(pending.annotation_id, { mode = 'direct' }, true)
  ui.error = report
  check(denial and denial:find('require review', 1, true), 'direct edit denied')
  same(#request('jobs.assignments', {}).tasks, 1, 'denied request starts no work')
  same(text.from_buffer(buf), replacement, 'unapproved draft cannot change source')

  local fork
  teammates.request('thread.fork', { op_id = require('teammates.workspace').operation_id() }, function(err, receipt)
    assert(not err, vim.inspect(err))
    fork = receipt
  end)
  await(function()
    return fork ~= nil
  end, 'fork at the current head')
  local select = vim.ui.select
  vim.ui.select = function(items, opts, choose)
    for _, item in ipairs(items) do
      if item.thread_id == fork.thread_id then
        check(opts.format_item(item):find(fork.thread_id, 1, true), 'history picker displays child ID')
        choose(item)
        return
      end
    end
    error('missing child in thread list')
  end
  vim.cmd('TeammatesThreadHistory')
  await(function()
    return vim.api.nvim_buf_get_name(0):find('teammates://history/', 1, true)
  end, 'history opens in a separate view')
  vim.ui.select = select
  local history = table.concat(vim.api.nvim_buf_get_lines(0, 0, -1, true), '\n')
  check(history:find(fork.parent.version.frontiers, 1, true), 'history shows the immutable fork point')
  check(not vim.bo.modifiable, 'history cannot edit the checkout')
  vim.cmd('close')
  teammates.stop()
  local result = vim
    .system({ vim.v.progpath, '--headless', '-u', 'NONE', '-l', 'tests/neovim_integration.lua' }, {
      text = true,
      env = { TEAMMATES_REOPEN_CHILD = '1', TEAMMATES_TEST_ROOT = root, TEAMMATES_TEST_SCOPE = vim.json.encode(scope(pending)) },
    })
    :wait(20000)
  check(result.code == 0, 'fresh editor recovery:\n' .. (result.stdout or '') .. (result.stderr or ''))
  same(vim.fn.readfile(path), disk, 'disk contents preserved')
end

local ok, err = xpcall(integration, debug.traceback)
teammates.stop()
local function stop(process)
  if process then
    process:kill(15)
    process:wait(3000)
  end
end
stop(automation)
stop(owner)
if not child then
  vim.fn.delete(root, 'rf')
end
assert(ok, err)
print(('Teammates ACP integration checks passed: %d'):format(checks))
