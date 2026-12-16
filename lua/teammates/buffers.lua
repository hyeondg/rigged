local M = {}
local text = require('teammates.text')
local uv = vim.uv or vim.loop
local attachments = {}
local next_generation = 0
local admitted = {}
local max_bytes = 1024 * 1024
local seed = vim.fn.sha256(tostring(uv.hrtime()) .. ':' .. vim.fn.getpid() .. ':' .. tostring({}))
M.editor_id = table.concat({ seed:sub(1, 8), seed:sub(9, 12), seed:sub(13, 16), seed:sub(17, 20), seed:sub(21, 32) }, '-')

local function counter(value)
  return string.format('%.0f', value)
end

local function bump(entry)
  next_generation = next_generation + 1
  entry.generation = counter(next_generation)
end

local function valid_utf8(text)
  local i = 1
  while i <= #text do
    local a = text:byte(i)
    local count, low, high
    if a < 0x80 then
      count = 1
    elseif a >= 0xC2 and a <= 0xDF then
      count, low, high = 2, 0x80, 0xBF
    elseif a >= 0xE0 and a <= 0xEF then
      count = 3
      low = a == 0xE0 and 0xA0 or 0x80
      high = a == 0xED and 0x9F or 0xBF
    elseif a >= 0xF0 and a <= 0xF4 then
      count = 4
      low = a == 0xF0 and 0x90 or 0x80
      high = a == 0xF4 and 0x8F or 0xBF
    else
      return false
    end
    if i + count - 1 > #text then
      return false
    end
    if count > 1 then
      local b = text:byte(i + 1)
      if b < low or b > high then
        return false
      end
      for j = i + 2, i + count - 1 do
        local c = text:byte(j)
        if c < 0x80 or c > 0xBF then
          return false
        end
      end
    end
    i = i + count
  end
  return true
end

local function validate_lines(lines)
  if type(lines) ~= 'table' or #lines == 0 then
    return nil, 'A snapshot must contain at least one text line'
  end
  local size = #lines - 1
  for _, line in ipairs(lines) do
    if type(line) ~= 'string' or line:find('\n', 1, true) or line:find('\0', 1, true) or not valid_utf8(line) then
      return nil, 'Only UTF-8 lines without NUL or embedded LF are supported'
    end
    size = size + #line
  end
  if size > max_bytes then
    return nil, 'The buffer exceeds the 1 MiB capture limit'
  end
  return true
end

function M.content_hash(lines)
  return vim.fn.sha256(table.concat(lines, '\n'))
end

function M.path(buf, root)
  if not vim.api.nvim_buf_is_valid(buf) or not vim.api.nvim_buf_is_loaded(buf) then
    return nil, 'The source buffer is no longer loaded'
  end
  local name = vim.api.nvim_buf_get_name(buf)
  if name == '' or vim.bo[buf].buftype ~= '' then
    return nil, 'Select a named file buffer before asking Teammates'
  end
  local path = vim.fs.normalize(name)
  root = vim.fs.normalize(root):gsub('/+$', '')
  if path:sub(1, #root + 1) ~= root .. '/' then
    return nil, 'The file is outside the configured project root'
  end
  local relative = path:sub(#root + 2)
  local current = root
  local parts = vim.split(relative, '/', { plain = true })
  for index, part in ipairs(parts) do
    if part == '' or part == '.' or part == '..' then
      return nil, 'The file path is not normalized'
    end
    current = current .. '/' .. part
    local stat = uv.fs_lstat(current)
    if not stat then
      return nil, 'The MVP requires an existing regular file'
    end
    if stat.type == 'link' then
      return nil, 'Symlink paths are not supported'
    end
    if index == #parts and stat.type ~= 'file' then
      return nil, 'Only regular files can be captured'
    elseif index < #parts and stat.type ~= 'directory' then
      return nil, 'A path component is not a directory'
    end
  end
  return relative
end

local function attach(buf)
  local entry = attachments[buf]
  if entry and entry.active then
    return entry
  end
  entry = { active = true }
  bump(entry)
  attachments[buf] = entry
  local ok = vim.api.nvim_buf_attach(buf, false, {
    on_lines = function() end,
    on_reload = function()
      if attachments[buf] == entry then
        bump(entry)
      end
    end,
    on_detach = function()
      if attachments[buf] == entry then
        entry.active = false
        bump(entry)
      end
    end,
  })
  if not ok then
    entry.active = false
    return nil, 'Cannot attach to the source buffer'
  end
  return entry
end

-- Attachment and baseline capture occur together, without yielding to input.
-- The MVP captures on demand; callbacks invalidate leases, not journal keystrokes.
function M.capture(buf, root)
  local path, err = M.path(buf, root)
  if not path then
    return nil, err
  end
  if vim.bo[buf].binary then
    return nil, 'Binary buffers are not supported'
  end
  local encoding = vim.bo[buf].fileencoding:lower()
  if encoding ~= '' and encoding ~= 'utf-8' and encoding ~= 'utf8' then
    return nil, 'Only UTF-8 file encoding is supported'
  end
  local format = vim.bo[buf].fileformat
  if format ~= 'unix' and format ~= 'dos' then
    return nil, 'Only Unix and DOS line endings are supported'
  end
  local entry, attach_error = attach(buf)
  if not entry then
    return nil, attach_error
  end
  local lines = vim.api.nvim_buf_get_lines(buf, 0, -1, true)
  local valid, text_error = validate_lines(lines)
  if not valid then
    return nil, text_error
  end
  return {
    path = path,
    lines = lines,
    endofline = vim.bo[buf].endofline,
    fileformat = format,
    lease = {
      editor_id = M.editor_id,
      bufnr = buf,
      generation = entry.generation,
      changedtick = counter(vim.api.nvim_buf_get_changedtick(buf)),
    },
  }
end

local function equal_lines(left, right)
  if #left ~= #right then
    return false
  end
  for index, line in ipairs(left) do
    if line ~= right[index] then
      return false
    end
  end
  return true
end

local function preflight(proposal, root, is_current)
  if not is_current(proposal.run_id, proposal.run_generation) then
    return nil, 'The run was cancelled, disconnected, or replaced'
  end
  local base = proposal.base
  local lease = base and base.lease
  if not lease or lease.editor_id ~= M.editor_id then
    return nil, 'This proposal belongs to another editor instance; start a fresh run'
  end
  local buf = lease.bufnr
  local entry = attachments[buf]
  if not entry or not entry.active or entry.generation ~= lease.generation then
    return nil, 'The source buffer was reloaded, detached, or reattached'
  end
  local current, err = M.capture(buf, root)
  if not current then
    return nil, err
  end
  if not vim.bo[buf].modifiable then
    return nil, 'The source buffer is not modifiable'
  end
  if
    current.path ~= base.path
    or current.lease.changedtick ~= lease.changedtick
    or current.lease.generation ~= lease.generation
    or current.endofline ~= base.endofline
    or current.fileformat ~= base.fileformat
    or not equal_lines(current.lines, base.lines)
  then
    return nil, 'The source buffer changed after capture; the proposal is stale'
  end
  return buf
end

-- This function must run as one non-yielding editor callback. It never saves.
function M.apply(proposal, root, is_current)
  local token = proposal.apply_token
  if type(token) ~= 'string' or token == '' or proposal.status ~= 'applying' then
    return { status = 'failed', detail = 'The sidecar has not prepared this proposal' }
  end
  if admitted[token] then
    if admitted[token].proposal_id ~= proposal.id then
      return { status = 'failed', detail = 'Apply token belongs to another proposal' }
    end
    return vim.deepcopy(admitted[token].receipt)
  end
  local valid, err = validate_lines(proposal.replacement_lines)
  if not valid then
    return { status = 'failed', detail = err }
  end
  local buf, reason = preflight(proposal, root, is_current)
  if not buf then
    return { status = 'stale', detail = reason }
  end
  local receipt
  local ok, failure = pcall(vim.api.nvim_buf_call, buf, function()
    -- Close the preceding undo block without changing the option's value.
    -- Revalidate afterwards because option/window hooks can run synchronously.
    vim.cmd('let &g:undolevels = &g:undolevels')
    local checked, changed = preflight(proposal, root, is_current)
    if not checked then
      receipt = { status = 'stale', detail = changed }
      return
    end
    admitted[token] = { proposal_id = proposal.id, receipt = { status = 'unknown', detail = 'Application outcome is unresolved' } }
    text.set_buffer(buf, table.concat(proposal.replacement_lines, '\n') .. (proposal.base.endofline and '\n' or ''))
    local observed = vim.api.nvim_buf_get_lines(buf, 0, -1, true)
    receipt = { status = 'applied', observed_hash = M.content_hash(observed), detail = 'Applied to the unsaved Neovim buffer' }
  end)
  if not ok then
    receipt = { status = admitted[token] and 'unknown' or 'failed', detail = tostring(failure) }
  end
  if admitted[token] then
    admitted[token].receipt = vim.deepcopy(receipt)
  end
  return receipt
end

return M
