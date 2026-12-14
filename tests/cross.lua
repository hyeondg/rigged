vim.opt.runtimepath:prepend(vim.fn.getcwd())
local dir = arg[1]
local root = dir .. '/repo'
local uv = vim.uv or vim.loop
vim.cmd('edit ' .. root .. '/demo.txt')
local buf = vim.api.nvim_get_current_buf()
local rig = require('rigged')
rig.setup({ root = root, socket = dir .. '/owner', outbox_dir = dir .. '/nv', provider = 'mock' })
local function wait(fn)
  assert(vim.wait(12000, fn, 10), vim.inspect(rig.status()))
end
local function doc()
  return rig.status().workspace.documents[buf]
end
local function insert(pos, val)
  vim.api.nvim_buf_set_text(buf, 0, pos, 0, pos, { val })
end
rig.attach()
wait(function()
  return doc() and doc().document_id and rig.status().workspace.queued == 0
end)
vim.fn.writefile({}, dir .. '/attached')
wait(function()
  return doc() and #doc().annotations == 1
end)
local a = doc().annotations[1]
assert(a.original.quote == '한😀')
rig.reply(a.annotation_id .. ' from nvim')
insert(0, 'NV')
wait(function()
  return doc().annotations[1] and doc().annotations[1].status == 'resolved'
end)
rig.reopen(a.annotation_id)
wait(function()
  return uv.fs_stat(dir .. '/go')
end)
insert(0, 'peer')
rig.comment('during disconnect', { start = 0, ['end'] = 4 })
wait(function()
  return #doc().annotations == 3 and rig.status().workspace.queued == 0
end)
local text = require('rigged.text').from_buffer(buf)
assert(text:find('VS') and text:find('peer'))
vim.fn.writefile(vim.split(text, '\n', { plain = true }), dir .. '/done', 'b')
rig.stop()
