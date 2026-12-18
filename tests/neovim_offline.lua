vim.env.TEAMMATES_ACP_CONFIG = vim.fn.getcwd() .. '/tests/agents.json'
-- Journal an unknown document and a composer barrier before an owner exists.
vim.opt.runtimepath:prepend(vim.fn.getcwd())
local dir = vim.fn.tempname()
assert(vim.fn.mkdir(dir, 'p', 448) == 1)
local root = (vim.uv or vim.loop).fs_realpath(dir)
local opts = { root = root, socket = root .. '/server', outbox_dir = root .. '/pending' }
local teammates = require('teammates')
vim.fn.writefile({ 'hello' }, root .. '/sample')
vim.cmd('edit ' .. vim.fn.fnameescape(root .. '/sample'))
local buf = vim.api.nvim_get_current_buf()
local function insert(s)
  vim.api.nvim_buf_set_text(buf, 0, 0, 0, 0, { s })
end
teammates.setup(opts)
teammates.attach()
insert('한😀')
local submit
local input = vim.ui.input
vim.ui.input = function(_, cb)
  submit = cb
end
teammates.comment(nil, { start = 0, ['end'] = 7 })
vim.ui.input = input
insert('later')
vim.cmd('enew!')
submit('frozen offline')
assert(teammates.status().workspace.queued == 4, vim.inspect(teammates.status()))
teammates.stop()
local server = vim.system({ vim.env.TEAMMATES_BIN or 'target/debug/teammates', 'serve', '--db', root .. '/db', '--root', root, '--socket', opts.socket })
local automation
local ok, err = pcall(function()
  local uv = vim.uv or vim.loop
  assert(
    vim.wait(5000, function()
      return uv.fs_stat(opts.socket) ~= nil
    end, 10),
    'workspace unavailable'
  )
  opts.automation_socket = root .. '/jobs'
  automation = vim.system({
    'target/debug/teammates-automation',
    '--workspace-socket',
    opts.socket,
    '--socket',
    opts.automation_socket,
    '--root',
    root,
    '--db',
    root .. '/db',
  })
  assert(
    vim.wait(5000, function()
      return uv.fs_stat(opts.automation_socket) ~= nil
    end, 10),
    'automation unavailable'
  )
  vim.cmd('edit! ' .. vim.fn.fnameescape(root .. '/sample'))
  buf = vim.api.nvim_get_current_buf()
  teammates.setup(opts)
  teammates.attach()
  local function ready()
    local ws = teammates.status().workspace
    local d = ws.documents[buf]
    return ws.queued == 0 and d and #d.annotations == 1
  end
  assert(vim.wait(10000, ready, 10), vim.inspect(teammates.status()))
  local d = teammates.status().workspace.documents[buf]
  assert(d.annotations[1].original.quote == '한😀', vim.inspect(d))
  assert(vim.api.nvim_get_current_line() == 'later한😀hello')
  assert(vim.fn.readfile(root .. '/sample')[1] == 'hello')
  local prompt
  vim.ui.input = function(_, cb)
    prompt = cb
  end
  teammates.ask(nil, { start = 5, ['end'] = 12 })
  assert(
    vim.wait(5000, function()
      return prompt ~= nil
    end, 10),
    'selection prompt did not open'
  )
  vim.ui.input = input
  insert('new')
  prompt('Explain the original prefix')
  assert(
    vim.wait(5000, function()
      for _, run in pairs(teammates.status().runs) do
        if run.draft and run.status == 'completed' then
          return true
        end
      end
      return false
    end, 10),
    'ACP did not finish'
  )
  local _, run = next(teammates.status().runs)
  local proposal = run.draft
  local pinned
  teammates.request('agent.events', { thread_id = run.thread_id, run_id = run.id }, function(failure, result)
    assert(not failure, vim.inspect(failure))
    for _, event in ipairs(result.events) do
      if event.kind == 'run.context_pinned' then
        pinned = event.payload
      end
    end
  end)
  assert(
    vim.wait(5000, function()
      return pinned ~= nil
    end, 10),
    'missing run context'
  )
  assert(pinned.selection.root.text == '한😀', vim.inspect(pinned))
  assert(pinned.selection.threads[1].annotation_id == d.annotations[1].annotation_id)
  assert(proposal.base.lines[1] == 'later한😀hello')
end)
teammates.stop()
if automation then
  automation:kill(15)
  automation:wait(3000)
end
server:kill(15)
server:wait(3000)
assert(ok, err)
print('Offline Neovim registration and capture replay passed')
