vim.opt.runtimepath:prepend(vim.fn.getcwd())
local dir = arg[1]
local root = dir .. '/repo'
local uv = vim.uv or vim.loop
vim.cmd('edit ' .. root .. '/demo.txt')
local buf = vim.api.nvim_get_current_buf()
local teammates = require('teammates')
teammates.setup({ root = root, socket = dir .. '/owner', outbox_dir = dir .. '/nv' })
local function wait(fn)
  assert(vim.wait(12000, fn, 10), vim.inspect(teammates.status()))
end
local function doc()
  return teammates.status().workspace.documents[buf]
end
local function insert(pos, val)
  vim.api.nvim_buf_set_text(buf, 0, pos, 0, pos, { val })
end
teammates.attach()
wait(function()
  return doc() and doc().document_id and teammates.status().workspace.queued == 0
end)
vim.fn.writefile({}, dir .. '/attached')
wait(function()
  return doc() and #doc().annotations == 1
end)
local a = doc().annotations[1]
assert(a.original.quote == '한😀')
teammates.reply(a.annotation_id .. ' from nvim')
insert(0, 'NV')
wait(function()
  return doc().annotations[1] and doc().annotations[1].status == 'resolved'
end)
teammates.reopen(a.annotation_id)
wait(function()
  return uv.fs_stat(dir .. '/go')
end)
insert(0, 'peer')
teammates.comment('during disconnect', { start = 0, ['end'] = 4 })
wait(function()
  return #doc().annotations == 3 and teammates.status().workspace.queued == 0
end)
local text = require('teammates.text').from_buffer(buf)
assert(text:find('VS') and text:find('peer'))
vim.fn.writefile(vim.split(text, '\n', { plain = true }), dir .. '/done', 'b')
teammates.stop()

wait(function()
  return uv.fs_stat(dir .. '/child')
end)
local child = vim.fn.readfile(dir .. '/child')[1]
teammates.setup({ root = root, socket = dir .. '/owner', outbox_dir = dir .. '/nv', thread_id = child })
teammates.attach()
wait(function()
  return teammates.status().ready and doc() and doc().document_id and teammates.status().workspace.queued == 0
end)
assert(teammates.status().thread_id == child)
insert(0, 'child:')
local flushed, failure
teammates.flush(function(err)
  failure, flushed = err, true
end, buf)
wait(function()
  return flushed and teammates.status().workspace.queued == 0
end)
assert(not failure, vim.inspect(failure))
assert(require('teammates.text').from_buffer(buf) == 'child:' .. text)
vim.fn.writefile({}, dir .. '/child-done')
teammates.stop()
