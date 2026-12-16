-- Run from the repository root:
-- nvim --headless -u NONE -l tests/neovim.lua
vim.opt.runtimepath:prepend(vim.fn.getcwd())
local buffers = require('teammates.buffers')
local Transport = require('teammates.transport')
local root = vim.fn.tempname()
vim.fn.mkdir(root, 'p')
root = (vim.uv or vim.loop).fs_realpath(root)
local checks = 0
local files = 0

local function check(value, message)
  assert(value, message)
  checks = checks + 1
end

local function same(left, right, message)
  check(vim.deep_equal(left, right), message .. '\nactual: ' .. vim.inspect(left) .. '\nexpected: ' .. vim.inspect(right))
end

local function source(lines)
  files = files + 1
  local path = root .. '/source-' .. files .. '.rs'
  vim.fn.writefile(lines, path)
  vim.cmd('edit! ' .. vim.fn.fnameescape(path))
  return vim.api.nvim_get_current_buf(), path
end

local function proposal(base, replacement, token)
  base.id = 'snapshot-test'
  base.session_id = 'session-test'
  base.content_hash = buffers.content_hash(base.lines)
  return {
    id = 'proposal-' .. token,
    session_id = 'session-test',
    run_id = 'run-test',
    run_generation = '1',
    base = base,
    replacement_lines = replacement,
    status = 'applying',
    apply_token = token,
    reason = 'test fixture',
  }
end

local function admitted()
  return true
end

local function run()
  do
    local sent
    local client = Transport.new({ socket = 'fixture', thread_id = 'left' })
    client.process = {
      write = function(_, data)
        sent = vim.json.decode(data)
      end,
    }
    local intent = { op_id = 'queued', document_id = 'file' }
    client:request('document.edit_local', intent)
    same(sent.params.thread_id, 'left', 'edit carries the selected Thread')
    same(intent.thread_id, nil, 'transport leaves the queued intent untouched')
    local rejected
    client:request('document.edit_local', { thread_id = 'right' }, function(err)
      rejected = err.code
    end)
    same(rejected, 'thread_mismatch', 'child connection cannot relabel queued edits')
  end
  do
    local ui = require('teammates.ui')
    same(ui.author('github:alice'), 'Ⓐ github:alice', 'round GitHub author initial')
    same(ui.author('member:bob'), 'Ⓑ member:bob', 'round member initial')
    same(ui.author('You', 'Carlos'), 'Ⓒ You', 'signed in user initial')
    same(ui.author('홍길동'), '◉ 홍길동', 'non-Latin author fallback')
    ui.reset('Discussion')
    ui.append('Quote\nmember:bob\nReply\ngithub:alice\n', { 1 })
    local lines = vim.api.nvim_buf_get_lines(vim.fn.bufnr('teammates://activity'), 2, -1, true)
    same(lines, { 'Quote', 'Ⓑ member:bob', 'Reply', 'github:alice', '' }, 'only author rows receive icons')
  end
  do
    local buf = source({ 'original' })
    local base = assert(buffers.capture(buf, root))
    vim.api.nvim_buf_set_lines(buf, 0, -1, true, { 'human change' })
    local result = buffers.apply(proposal(base, { 'agent change' }, 'stale'), root, admitted)
    same(result.status, 'stale', 'stale proposal is rejected')
    same(vim.api.nvim_buf_get_lines(buf, 0, -1, true), { 'human change' }, 'stale apply preserves human text')
  end

  do
    local buf = source({ 'first', 'unchanged', 'last' })
    local base = assert(buffers.capture(buf, root))
    local ns = vim.api.nvim_create_namespace('teammates-granular-proposal-test')
    local mark = vim.api.nvim_buf_set_extmark(buf, ns, 1, 3, {})
    local result = buffers.apply(proposal(base, { 'FIRST', 'unchanged', 'LAST' }, 'granular'), root, admitted)
    same(result.status, 'applied', 'a proposal with separate edits applies successfully')
    same(vim.api.nvim_buf_get_extmark_by_id(buf, ns, mark, {}), { 1, 3 }, 'proposal splices preserve marks in unchanged lines')
    vim.cmd('undo')
    same(vim.api.nvim_buf_get_lines(buf, 0, -1, true), base.lines, 'all proposal splices form one undo unit')
  end

  do
    local buf = source({ 'same text' })
    local base = assert(buffers.capture(buf, root))
    vim.cmd('edit!')
    local renewed = assert(buffers.capture(buf, root))
    check(base.lease.generation ~= renewed.lease.generation, 'reload invalidates attachment generation')
    local result = buffers.apply(proposal(base, { 'changed' }, 'reload'), root, admitted)
    same(result.status, 'stale', 'old attachment cannot apply after reload')
  end

  do
    local buf, path = source({ 'let 이름 = "처음";' })
    vim.api.nvim_buf_set_lines(buf, 0, -1, true, { 'let 이름 = "사람";' })
    local base = assert(buffers.capture(buf, root))
    local patch = proposal(base, { 'let 이름 = "안녕 🌍";', 'println!("{}", 이름);' }, 'unicode')
    local result = buffers.apply(patch, root, admitted)
    same(result.status, 'applied', 'Unicode replacement is applied')
    same(vim.api.nvim_buf_get_lines(buf, 0, -1, true), patch.replacement_lines, 'Unicode bytes remain intact')
    same(result.observed_hash, buffers.content_hash(patch.replacement_lines), 'receipt hashes actual buffer content')
    same(vim.fn.readfile(path), { 'let 이름 = "처음";' }, 'applying does not write the file')
    check(vim.bo[buf].modified, 'source remains an unsaved modified buffer')
    local tick = vim.api.nvim_buf_get_changedtick(buf)
    same(buffers.apply(patch, root, admitted), result, 'duplicate apply token returns its existing receipt')
    same(vim.api.nvim_buf_get_changedtick(buf), tick, 'duplicate apply does not edit again')
    vim.cmd('undo')
    same(vim.api.nvim_buf_get_lines(buf, 0, -1, true), base.lines, 'one undo removes only the agent edit')
    vim.cmd('undo')
    same(vim.api.nvim_buf_get_lines(buf, 0, -1, true), { 'let 이름 = "처음";' }, 'previous human edit remains a separate undo step')
  end

  do
    local buf = source({ 'original' })
    local base = assert(buffers.capture(buf, root))
    local result = buffers.apply(proposal(base, { 'cancelled output' }, 'cancel'), root, function()
      return false
    end)
    same(result.status, 'stale', 'local cancellation fence rejects a delayed apply')
    same(vim.api.nvim_buf_get_lines(buf, 0, -1, true), base.lines, 'cancelled apply preserves text')
    vim.bo[buf].endofline = not base.endofline
    result = buffers.apply(proposal(base, { 'changed' }, 'eof'), root, admitted)
    same(result.status, 'stale', 'final-newline precondition is checked independently')
  end

  do
    local buf = source({ 'valid' })
    vim.api.nvim_buf_set_lines(buf, 0, -1, true, { string.char(0xFF) })
    local snapshot, message = buffers.capture(buf, root)
    check(snapshot == nil and message:find('UTF%-8') ~= nil, 'invalid UTF-8 is rejected before transport')
  end

  do
    local events, responses, failures = {}, {}, {}
    local transport = Transport.new({
      cmd = { 'unused' },
      on_event = function(event, data)
        table.insert(events, { event, data })
      end,
    })
    transport.pending['request-test'] = function(err, result)
      table.insert(responses, { err = err, result = result })
    end
    local wire = vim.json.encode({ v = 1, event = 'text', data = { text = '안녕 🌍' } })
      .. '\n'
      .. vim.json.encode({ v = 1, id = 'request-test', result = { answer = 'ok' } })
      .. '\n'
    for index = 1, #wire do
      transport:_on_data(wire:sub(index, index))
    end
    same(events, { { 'text', { text = '안녕 🌍' } } }, 'one-byte fragments preserve complete UTF-8 frames')
    same(responses, { { result = { answer = 'ok' } } }, 'response resolves its callback once')
    transport.pending.waiting = function(err)
      table.insert(failures, err.code)
    end
    transport:_finish('test exit')
    same(failures, { 'transport_closed' }, 'sidecar exit fails pending callbacks')
    transport:_finish('second exit')
    same(#failures, 1, 'exit notification is idempotent')
  end

  do
    local stopped = false
    local transport = Transport.new({
      cmd = { 'unused' },
      max_frame = 16,
      on_exit = function()
        stopped = true
      end,
    })
    transport:_on_data(string.rep('x', 17))
    check(stopped and transport.closed, 'oversized partial frames close the connection')
  end

  do
    local buf, path = source({ 'regular' })
    local linked = root .. '/linked.rs'
    assert((vim.uv or vim.loop).fs_symlink(path, linked))
    vim.api.nvim_buf_set_name(buf, linked)
    local capture, message = buffers.capture(buf, root)
    check(capture == nil and message:find('Symlink', 1, true) ~= nil, 'symlink files are rejected')
  end
end

local ok, err = xpcall(run, debug.traceback)
vim.fn.delete(root, 'rf')
if not ok then
  io.stderr:write(err .. '\n')
  vim.cmd('cquit 1')
else
  print(('Teammates Neovim checks passed: %d'):format(checks))
  vim.cmd('qa!')
end
