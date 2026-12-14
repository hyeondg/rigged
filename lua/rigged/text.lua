local M = {}

local function boundary(text, offset)
  local byte = text:byte(offset + 1)
  return not byte or byte < 0x80 or byte >= 0xC0
end

local function trim(before, after, start)
  local prefix, limit = 0, math.min(#before, #after)
  while prefix < limit and before:byte(prefix + 1) == after:byte(prefix + 1) do
    prefix = prefix + 1
  end
  while prefix > 0 and (not boundary(before, prefix) or not boundary(after, prefix)) do
    prefix = prefix - 1
  end
  local suffix = 0
  while suffix < #before - prefix and suffix < #after - prefix and before:byte(#before - suffix) == after:byte(#after - suffix) do
    suffix = suffix + 1
  end
  while suffix > 0 and (not boundary(before, #before - suffix) or not boundary(after, #after - suffix)) do
    suffix = suffix - 1
  end
  if prefix == #before and prefix == #after then
    return nil
  end
  return { start = start + prefix, ['end'] = start + #before - suffix, text = after:sub(prefix + 1, #after - suffix) }
end

function M.lines(text)
  local eol = text:sub(-1) == '\n'
  local body = eol and text:sub(1, -2) or text
  return vim.split(body, '\n', { plain = true }), eol
end

function M.from_buffer(buf)
  return table.concat(vim.api.nvim_buf_get_lines(buf, 0, -1, true), '\n') .. (vim.bo[buf].endofline and '\n' or '')
end

local function offsets(text)
  local result = { 0 }
  local from = 1
  while true do
    local newline = text:find('\n', from, true)
    if not newline then
      break
    end
    result[#result + 1] = newline
    from = newline + 1
  end
  return result
end

-- Ranges are UTF-8 byte offsets against one immutable base. Line-level diff
-- identifies independent hunks; trimming preserves unchanged text within them.
function M.edits(before, after)
  if before == after then
    return {}
  end
  local ok, hunks = pcall(vim.diff, before, after, { result_type = 'indices', algorithm = 'histogram' })
  if not ok or #hunks == 0 then
    return { trim(before, after, 0) }
  end
  local a, b, result = offsets(before), offsets(after), {}
  for _, hunk in ipairs(hunks) do
    local ar = hunk[1] - (hunk[2] > 0 and 1 or 0)
    local br = hunk[3] - (hunk[4] > 0 and 1 or 0)
    local ac, bc = hunk[2], hunk[4]
    -- Context before a hunk includes the separating LF for an EOF insertion.
    if ar > 0 and br > 0 then
      ar, br, ac, bc = ar - 1, br - 1, ac + 1, bc + 1
    end
    local first = a[ar + 1] or #before
    local last = a[ar + ac + 1] or #before
    local new_first = b[br + 1] or #after
    local new_last = b[br + bc + 1] or #after
    local edit = trim(before:sub(first + 1, last), after:sub(new_first + 1, new_last), first)
    if edit then
      result[#result + 1] = edit
    end
  end
  -- Preserve correctness if a diff implementation reports unusual EOF hunks.
  if M.apply(before, result) ~= after then
    return { trim(before, after, 0) }
  end
  return result
end

function M.apply(text, edits)
  for index = #edits, 1, -1 do
    local edit = edits[index]
    text = text:sub(1, edit.start) .. edit.text .. text:sub(edit['end'] + 1)
  end
  return text
end

local function overlap(left, right)
  if left.start == left['end'] then
    return left.start >= right.start and left.start <= right['end']
  end
  if right.start == right['end'] then
    return right.start >= left.start and right.start <= left['end']
  end
  return math.max(left.start, right.start) < math.min(left['end'], right['end'])
end

-- Conservative reconciliation: overlapping concurrent changes are retained for
-- review. There is no last-writer-wins replacement of either participant's text.
function M.rebase(base, local_text, remote_text)
  if local_text == base then
    return remote_text
  end
  if remote_text == base then
    return local_text
  end
  local local_edits, remote_edits = M.edits(base, local_text), M.edits(base, remote_text)
  local transformed = {}
  for _, edit in ipairs(local_edits) do
    local shift = 0
    for _, remote in ipairs(remote_edits) do
      if overlap(edit, remote) then
        return nil, 'Local and remote edits overlap; both versions were preserved'
      end
      if remote['end'] <= edit.start then
        shift = shift + #remote.text - (remote['end'] - remote.start)
      end
    end
    transformed[#transformed + 1] = { start = edit.start + shift, ['end'] = edit['end'] + shift, text = edit.text }
  end
  return M.apply(remote_text, transformed)
end

function M.point(text, offset)
  assert(offset >= 0 and offset <= #text and boundary(text, offset), 'Invalid UTF-8 byte offset')
  local row, last, from = 0, 0, 1
  while true do
    local newline = text:find('\n', from, true)
    if not newline or newline > offset then
      break
    end
    row, last, from = row + 1, newline, newline + 1
  end
  return row, offset - last
end

-- No yielding: the caller checks its lease before entering. Calls are ordered
-- from the end so every range still refers to the same original buffer text.
function M.set_buffer(buf, target, before_each)
  local before_lines = vim.api.nvim_buf_get_lines(buf, 0, -1, true)
  local before = table.concat(before_lines, '\n')
  local target_lines, eol = M.lines(target)
  local body = table.concat(target_lines, '\n')
  local edits = M.edits(before, body)
  local projected = before
  for index = #edits, 1, -1 do
    local edit = edits[index]
    local sr, sc = M.point(before, edit.start)
    local er, ec = M.point(before, edit['end'])
    if index < #edits then
      vim.cmd('undojoin')
    end
    projected = M.apply(projected, { edit })
    if before_each then
      before_each(projected .. (vim.bo[buf].endofline and '\n' or ''))
    end
    vim.api.nvim_buf_set_text(buf, sr, sc, er, ec, vim.split(edit.text, '\n', { plain = true }))
    if table.concat(vim.api.nvim_buf_get_lines(buf, 0, -1, true), '\n') ~= projected then
      error('The buffer changed during splice application')
    end
  end
  if before_each then
    before_each(target)
  end
  vim.bo[buf].endofline = eol
  return #edits
end

return M
