vim.env.RIGGED_ACP_CONFIG = vim.fn.getcwd() .. '/tests/agents.json'
-- Journal an unknown document and a composer barrier before an owner exists.
vim.opt.runtimepath:prepend(vim.fn.getcwd())
local dir = vim.fn.tempname()
assert(vim.fn.mkdir(dir, 'p', 448) == 1)
local root = (vim.uv or vim.loop).fs_realpath(dir)
local opts = { root = root, socket = root .. '/server', outbox_dir = root .. '/pending' }
local rig = require('rigged')
vim.fn.writefile({ 'hello' }, root .. '/sample')
vim.cmd('edit ' .. vim.fn.fnameescape(root .. '/sample'))
local buf = vim.api.nvim_get_current_buf()
local function insert(s)
  vim.api.nvim_buf_set_text(buf, 0, 0, 0, 0, { s })
end
rig.setup(opts)
rig.attach()
insert('한😀')
local submit
local input = vim.ui.input
vim.ui.input = function(_, cb)
  submit = cb
end
rig.comment(nil, { start = 0, ['end'] = 7 })
vim.ui.input = input
insert('later')
vim.cmd('enew!')
submit('frozen offline')
assert(rig.status().workspace.queued == 4, vim.inspect(rig.status()))
rig.stop()
local server = vim.system({ vim.env.RIGGED_BIN or 'target/debug/rigged', 'serve', '--db', root .. '/db', '--root', root, '--socket', opts.socket })
local ok, err = pcall(function()
  vim.cmd('edit! ' .. vim.fn.fnameescape(root .. '/sample'))
  buf = vim.api.nvim_get_current_buf()
  rig.setup(opts)
  rig.attach()
  local function ready()
    local ws = rig.status().workspace
    local d = ws.documents[buf]
    return ws.queued == 0 and d and #d.annotations == 1
  end
  assert(vim.wait(10000, ready, 10), vim.inspect(rig.status()))
  local d = rig.status().workspace.documents[buf]
  assert(d.annotations[1].original.quote == '한😀', vim.inspect(d))
  assert(vim.api.nvim_get_current_line() == 'later한😀hello')
  assert(vim.fn.readfile(root .. '/sample')[1] == 'hello')
  local prompt
  vim.ui.input = function(_, cb)
    prompt = cb
  end
  rig.ask(nil, { start = 5, ['end'] = 12 })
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
      return rig.status().latest_proposal ~= nil
    end, 10),
    'ACP did not finish'
  )
  local status = rig.status()
  local proposal = status.proposals[status.latest_proposal]
  local pinned
  rig.request('run.context', { run_id = proposal.run_id }, function(failure, result)
    assert(not failure, vim.inspect(failure))
    pinned = result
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
rig.stop()
server:kill(15)
server:wait(3000)
assert(ok, err)
print('Offline Neovim registration and capture replay passed')
