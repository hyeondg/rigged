local M = {}
local uv = vim.uv or vim.loop
local attachments = {}
local next_generation = 0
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

return M
