local M = {}
local activity_buf
local review_buffers = {}

local function scratch(name, lines, filetype)
  local buf = vim.api.nvim_create_buf(false, true)
  vim.api.nvim_buf_set_name(buf, name)
  vim.bo[buf].buftype = 'nofile'
  vim.bo[buf].bufhidden = 'hide'
  vim.bo[buf].swapfile = false
  vim.bo[buf].undolevels = -1
  vim.bo[buf].filetype = filetype or 'markdown'
  vim.api.nvim_buf_set_lines(buf, 0, -1, true, lines)
  vim.bo[buf].modifiable = false
  return buf
end

local function ensure()
  if not activity_buf or not vim.api.nvim_buf_is_valid(activity_buf) then
    activity_buf = scratch('teammates://activity', {
      '# Teammates',
      '',
      'Use :TeammatesAsk <prompt> from a source buffer.',
      'Review proposals with :TeammatesReview; apply with :TeammatesApply or reject with :TeammatesReject.',
      'Use :TeammatesAttach to join shared editing; :TeammatesComment and :TeammatesThreads manage annotations.',
      'Exchange replica packets with :TeammatesSyncExport / :TeammatesSyncImport.',
      '',
    })
  end
  return activity_buf
end

function M.open()
  local buf = ensure()
  local windows = vim.fn.win_findbuf(buf)
  if #windows > 0 then
    vim.api.nvim_set_current_win(windows[1])
    return
  end
  vim.cmd('botright vsplit')
  vim.api.nvim_win_set_buf(0, buf)
  vim.wo.wrap = true
  vim.wo.number = false
  vim.wo.relativenumber = false
end

function M.reset(title)
  local buf = ensure()
  vim.bo[buf].modifiable = true
  vim.api.nvim_buf_set_lines(buf, 0, -1, true, { '# Teammates — ' .. title:gsub('[\r\n]', ' '), '' })
  vim.bo[buf].modifiable = false
end

function M.author(name, identity)
  local label = (identity or name):gsub('^github:', ''):gsub('^member:', '')
  local initial = label:match('^%s*([A-Za-z])')
  if label == 'Prompt' or label:match('^uid:%d+$') then
    initial = nil
  end
  local icon = initial and vim.fn.nr2char(0x24B6 + initial:upper():byte() - string.byte('A')) or '◉'
  return icon .. ' ' .. name
end

function M.append(lines, author_lines)
  if type(lines) == 'string' then
    lines = vim.split(lines, '\n', { plain = true })
  end
  for _, line in ipairs(author_lines or {}) do
    if type(line) == 'number' and lines[line + 1] then
      lines[line + 1] = M.author(lines[line + 1])
    end
  end
  local buf = ensure()
  vim.bo[buf].modifiable = true
  vim.api.nvim_buf_set_lines(buf, -1, -1, true, lines)
  vim.bo[buf].modifiable = false
end

function M.message(title, text)
  M.append({ '## ' .. title:gsub('[\r\n]', ' '), '' })
  M.append(tostring(text or ''))
  M.append({ '' })
end

function M.error(message)
  M.message('Error', message)
  vim.notify('Teammates: ' .. tostring(message), vim.log.levels.ERROR)
end

function M.proposal(proposal)
  local before = table.concat(proposal.base.lines, '\n') .. (proposal.base.endofline and '\n' or '')
  local after = table.concat(proposal.replacement_lines, '\n') .. (proposal.base.endofline and '\n' or '')
  local ok, diff = pcall(vim.diff, before, after, { result_type = 'unified', ctxlen = 3 })
  M.message('Proposal ' .. proposal.id, proposal.base.path .. '\n' .. proposal.reason)
  M.append({ 'Status: ' .. proposal.status, '', '```diff' })
  M.append(ok and diff ~= '' and diff or '(No textual difference)')
  M.append({ '```', '', ':TeammatesReview ' .. proposal.id, ':TeammatesApply ' .. proposal.id, ':TeammatesReject ' .. proposal.id, '' })
end

function M.review(proposal)
  local key = proposal.id
  local pair = review_buffers[key]
  if not pair or not vim.api.nvim_buf_is_valid(pair[1]) or not vim.api.nvim_buf_is_valid(pair[2]) then
    local extension = vim.fn.fnamemodify(proposal.base.path, ':e')
    local filetype = vim.filetype.match({ filename = proposal.base.path }) or extension
    pair = {
      scratch('teammates://proposal/' .. key .. '/before', proposal.base.lines, filetype),
      scratch('teammates://proposal/' .. key .. '/after', proposal.replacement_lines, filetype),
    }
    review_buffers[key] = pair
  end
  vim.cmd('tabnew')
  vim.api.nvim_win_set_buf(0, pair[1])
  vim.cmd('diffthis')
  vim.cmd('rightbelow vsplit')
  vim.api.nvim_win_set_buf(0, pair[2])
  vim.cmd('diffthis')
  vim.notify('Review ' .. proposal.base.path .. '. Use :TeammatesApply ' .. key .. ' or :TeammatesReject ' .. key)
end

function M.thread_history(head, ancestry, history)
  local lines = { 'Thread ' .. head.thread_id, 'Version ' .. head.version, '', 'Fork ancestry · nearest first' }
  if #ancestry.items == 0 then
    table.insert(lines, 'Primary thread')
  end
  for _, edge in ipairs(ancestry.items) do
    table.insert(lines, 'Parent ' .. edge.parent.thread_id)
    table.insert(lines, '  Fork point ' .. edge.parent.version)
    table.insert(lines, '  Inherited changes ' .. edge.inherited_through)
  end
  if not ancestry.done then
    table.insert(lines, 'Showing the nearest 64 ancestors.')
  end
  vim.list_extend(lines, { '', 'Changes · newest first' })
  if #history.items == 0 then
    table.insert(lines, 'No changes yet.')
  end
  for index = #history.items, 1, -1 do
    local item = history.items[index]
    local origin = item.inherited and ('  · inherited from ' .. item.origin_thread_id) or ''
    table.insert(lines, '#' .. item.sequence .. '  ' .. item.method .. origin)
    table.insert(lines, '  ' .. item.delta_id)
  end
  if head.after > 0 then
    table.insert(lines, head.after .. ' earlier changes retained.')
  end
  local buf = scratch('teammates://history/' .. tostring((vim.uv or vim.loop).hrtime()), lines, 'text')
  vim.bo[buf].bufhidden = 'wipe'
  vim.cmd('botright vsplit')
  vim.api.nvim_win_set_buf(0, buf)
end

function M.review_text(path, local_text, shared_text)
  local stamp = tostring((vim.uv or vim.loop).hrtime())
  local left = scratch('teammates://reconcile/' .. stamp .. '/local', vim.split(local_text, '\n', { plain = true }))
  local right = scratch('teammates://reconcile/' .. stamp .. '/shared', vim.split(shared_text, '\n', { plain = true }))
  vim.cmd('tabnew')
  vim.api.nvim_win_set_buf(0, left)
  vim.cmd('diffthis')
  vim.cmd('rightbelow vsplit')
  vim.api.nvim_win_set_buf(0, right)
  vim.cmd('diffthis')
  M.message(
    'Reconcile ' .. path,
    'Left: preserved local text. Right: shared text. Edit the source buffer, then :TeammatesReconcile submits your explicit resolution.'
  )
end

function M.event(event)
  local payload = event.payload
  local text
  if type(payload) == 'table' then
    if payload.truncated and type(payload.summary) == 'string' then
      text = payload.summary .. '\n(Stored event is larger than this display.)'
    elseif type(payload.answer) == 'string' then
      text = payload.answer
    elseif type(payload.prompt) == 'string' then
      text = payload.prompt
    elseif type(payload.message) == 'string' then
      text = payload.message
    elseif type(payload.name) == 'string' then
      text = payload.name
    end
  end
  if not text then
    local ok, json = pcall(vim.json.encode, payload)
    text = ok and json or tostring(payload)
    if #text > 1400 then
      text = text:sub(1, 1400) .. ' …'
    end
  end
  local title = tostring(event.sequence) .. ' · ' .. event.kind
  M.message(event.kind == 'run.started' and M.author(title, 'User') or title, text)
end

return M
