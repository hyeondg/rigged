local uv = vim.uv or vim.loop
local root = assert(uv.fs_realpath(vim.fn.getcwd()))
local marker = '/vscode-' .. vim.fn.sha256(root)

local function fail(message)
  if #vim.api.nvim_list_uis() > 0 then
    vim.fn.confirm('Rigged: ' .. message, '&Close', 1, 'Error')
  else
    io.stderr:write('Rigged: ' .. message .. '\n')
  end
  vim.cmd('cquit 1')
end

local function live_owner(directory)
  local info = uv.fs_lstat(directory)
  if not info or info.type ~= 'directory' or info.uid ~= uv.getuid() or bit.band(info.mode, 63) ~= 0 then
    return
  end
  local socket = directory .. '/owner.sock'
  local endpoint = uv.fs_lstat(socket)
  if not endpoint or endpoint.type ~= 'socket' or not uv.fs_lstat(directory .. marker) then
    return
  end
  -- A killed server can leave a socket on disk.
  local ok, channel = pcall(vim.fn.sockconnect, 'pipe', socket)
  if ok and channel > 0 then
    vim.fn.chanclose(channel)
    return socket
  end
end

local socket
for _, directory in ipairs(vim.fn.glob('/tmp/rigged-debug-*', true, true)) do
  local candidate = live_owner(directory)
  if candidate then
    if socket then
      fail('Multiple debug sessions for this checkout. Close all but one and retry.')
    end
    socket = candidate
  end
end
if not socket then
  fail('Start F5 or just debug in this checkout and wait for Rigged to connect.')
end

vim.opt.runtimepath:prepend(root)
vim.cmd.runtime('plugin/rigged.lua')
local rigged = require('rigged')
local ok, reason = pcall(rigged.setup, {
  root = root,
  socket = socket,
  outbox_dir = vim.fs.dirname(socket) .. '/nvim',
  provider = 'mock',
})
if not ok then
  fail(tostring(reason))
end
rigged.attach()
