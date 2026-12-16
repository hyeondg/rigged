local text = require('teammates.text')
local buffers = require('teammates.buffers')
local ui = require('teammates.ui')
local uv = vim.uv or vim.loop
local Workspace = {}
Workspace.__index = Workspace
local counter = 0

local function operation_id()
  counter = counter + 1
  local hash = vim.fn.sha256(buffers.editor_id .. ':' .. tostring(uv.hrtime()) .. ':' .. counter)
  return hash:sub(1, 8) .. '-' .. hash:sub(9, 12) .. '-' .. '8' .. hash:sub(14, 16) .. '-8' .. hash:sub(18, 20) .. '-' .. hash:sub(21, 32)
end

local function error_text(err)
  return type(err) == 'table' and tostring(err.message or err.code) or tostring(err)
end

local function resolution(annotation)
  if type(annotation.semantic_resolution) == 'table' then
    return annotation.semantic_resolution
  end
  return annotation.resolution or {}
end

local function selected_range(buf, range)
  if range and range.start then
    return range.start, range['end']
  end
  local lines = vim.api.nvim_buf_get_lines(buf, 0, -1, true)
  local first = math.max(1, range and range.line1 or vim.api.nvim_win_get_cursor(0)[1])
  local last = math.min(#lines, range and range.line2 or first)
  local start = 0
  for row = 1, first - 1 do
    start = start + #lines[row] + 1
  end
  local finish = start
  for row = first, last do
    finish = finish + #lines[row] + (row < last and 1 or 0)
  end
  return start, finish
end

local function active(self, entry)
  return not self.closed
    and self.entries[entry.buf] == entry
    and entry.active
    and vim.api.nvim_buf_is_valid(entry.buf)
    and vim.api.nvim_buf_is_loaded(entry.buf)
end

function Workspace.new(opts)
  local self = setmetatable({
    opts = opts,
    entries = {},
    closed = false,
    namespace = vim.api.nvim_create_namespace('teammates.comments'),
    last_threads = {},
  }, Workspace)
  vim.fn.mkdir(opts.outbox_dir, 'p')
  vim.api.nvim_set_hl(0, 'TeammatesThread', { default = true, link = 'DiagnosticInfo' })
  self.group = vim.api.nvim_create_augroup('TeammatesWorkspace', { clear = true })
  vim.api.nvim_create_autocmd('OptionSet', {
    group = self.group,
    pattern = { 'endofline', 'fileencoding', 'binary' },
    callback = function()
      self:_observe(self.entries[vim.api.nvim_get_current_buf()])
    end,
  })
  vim.api.nvim_create_autocmd('BufFilePost', {
    group = self.group,
    callback = function(args)
      local entry = self.entries[args.buf]
      if entry and active(self, entry) then
        self:_block(entry, 'The attached file was renamed. Reattach it after reconciling pending edits.')
      end
    end,
  })
  return self
end

function Workspace:_message(title, message)
  self.opts.message(title, message)
end
function Workspace:_error(message)
  self.opts.error(message)
end

function Workspace:_clear(entry)
  if vim.api.nvim_buf_is_valid(entry.buf) then
    vim.api.nvim_buf_clear_namespace(entry.buf, self.namespace, 0, -1)
  end
end

function Workspace:_persist(entry)
  if not entry.ack then
    return true
  end
  if entry.latest == entry.ack.text and not entry.inflight and not entry.blocked then
    pcall(uv.fs_unlink, entry.outbox)
    return true
  end
  local payload = {
    format = 'teammates-editor-pending-v1',
    root = self.opts.root,
    path = entry.path,
    document_id = entry.document_id,
    editor_id = buffers.editor_id,
    seq = entry.seq,
    base = entry.ack,
    text = entry.latest,
    submitted = (entry.inflight or entry.retry) and (entry.inflight or entry.retry).params,
    blocked = entry.blocked,
  }
  local ok, err = pcall(function()
    local encoded = vim.json.encode(payload)
    local temporary = entry.outbox .. '.tmp'
    local fd = assert(uv.fs_open(temporary, 'w', 384))
    local wrote, failure = uv.fs_write(fd, encoded, 0)
    if not wrote or wrote ~= #encoded then
      uv.fs_close(fd)
      error(failure or 'Incomplete pending-edit write')
    end
    assert(uv.fs_fsync(fd))
    assert(uv.fs_close(fd))
    assert(uv.fs_rename(temporary, entry.outbox))
  end)
  if not ok then
    self:_block(entry, 'Cannot preserve pending edits: ' .. tostring(err), true)
    return nil
  end
  return true
end

function Workspace:_finish_waiters(entry, err, bound)
  if not err and #entry.waiters > 0 and self.opts.semantic and not bound then
    self.opts.semantic:bind_all(function()
      if not active(self, entry) then
        self:_finish_waiters(entry, { code = 'detached', message = 'The source buffer was detached' })
      elseif entry.blocked then
        self:_finish_waiters(entry, { code = 'workspace_paused', message = entry.blocked })
      elseif entry.inflight or entry.reading or entry.latest ~= entry.ack.text then
        self:_schedule(entry)
      else
        self:_finish_waiters(entry, nil, true)
      end
    end)
    return
  end
  local waiters = entry.waiters
  entry.waiters = {}
  for _, callback in ipairs(waiters) do
    callback(err, not err and entry or nil)
  end
end

function Workspace:_block(entry, reason, no_persist)
  local changed = entry.blocked ~= reason
  entry.blocked = reason
  self:_clear(entry)
  if not no_persist then
    self:_persist(entry)
  end
  if changed then
    self:_message(
      'Shared document paused',
      entry.path
        .. '\n'
        .. reason
        .. '\nLocal text is retained in this buffer and pending-edit journal. :TeammatesRecover shows preserved versions.'
        .. '\nAfter reviewing both versions, :TeammatesReconcile submits this buffer as your explicit resolution.'
    )
  end
  self:_finish_waiters(entry, { code = 'workspace_paused', message = reason })
end

function Workspace:_schedule(entry)
  if entry.scheduled or not active(self, entry) then
    return
  end
  entry.scheduled = true
  vim.schedule(function()
    entry.scheduled = false
    if active(self, entry) then
      self:_flush(entry)
    end
  end)
end

-- The callback captures bytes immediately; deferring the read would associate
-- a later edit with an earlier changedtick. Delivery itself happens off textlock.
function Workspace:_observe(entry)
  if not entry or not active(self, entry) then
    return
  end
  local observed = text.from_buffer(entry.buf)
  if entry.projecting then
    if observed ~= entry.expected then
      entry.projection_error = 'Another callback changed the buffer while projecting shared text'
    end
    return
  end
  if observed == entry.latest then
    return
  end
  entry.seq = entry.seq + 1
  entry.latest = observed
  entry.tick = vim.api.nvim_buf_get_changedtick(entry.buf)
  self:_clear(entry)
  if self.shared and not entry.blocked then
    self:record(entry)
  end
  self:_schedule(entry)
end

function Workspace:_project(entry, target)
  if not active(self, entry) then
    return nil, 'The buffer was detached'
  end
  local capture, err = buffers.capture(entry.buf, self.opts.root)
  if not capture or capture.path ~= entry.path then
    return nil, err or 'The buffer path changed'
  end
  if not vim.bo[entry.buf].modifiable or text.from_buffer(entry.buf) ~= entry.latest then
    return nil, 'The local buffer changed before the remote projection could be applied'
  end
  if entry.latest == target then
    return true
  end
  local expected_seq, expected_tick = entry.seq, vim.api.nvim_buf_get_changedtick(entry.buf)
  entry.projecting, entry.projection_error = true, nil
  local ok, failure = pcall(vim.api.nvim_buf_call, entry.buf, function()
    vim.cmd('let &g:undolevels = &g:undolevels')
    if entry.seq ~= expected_seq or vim.api.nvim_buf_get_changedtick(entry.buf) ~= expected_tick or text.from_buffer(entry.buf) ~= entry.latest then
      error('Buffer lease changed during projection')
    end
    text.set_buffer(entry.buf, target, function(expected)
      if entry.projection_error then
        error(entry.projection_error)
      end
      entry.expected = expected
    end)
    if entry.projection_error then
      error(entry.projection_error)
    end
  end)
  entry.projecting, entry.expected = false, nil
  local observed = text.from_buffer(entry.buf)
  entry.latest, entry.tick = observed, vim.api.nvim_buf_get_changedtick(entry.buf)
  if not ok or observed ~= target then
    entry.seq = entry.seq + 1
    return nil, tostring(failure or 'Remote projection did not produce its expected text')
  end
  return true
end

function Workspace:_accept(entry, snapshot, local_base)
  if not active(self, entry) then
    return
  end
  if type(snapshot) ~= 'table' or type(snapshot.text) ~= 'string' or type(snapshot.version) ~= 'string' or snapshot.document_id ~= entry.document_id then
    self:_block(entry, 'The sidecar returned an invalid document snapshot')
    return
  end
  if snapshot.path ~= entry.path then
    entry.remote = snapshot
    self:_block(entry, 'The shared document moved to ' .. snapshot.path .. '; reopen and attach that path before editing it')
    return
  end
  local target, conflict = text.rebase(local_base, entry.latest, snapshot.text)
  entry.remote = snapshot
  if not target then
    self:_block(entry, conflict)
    return
  end
  entry.ack = snapshot
  local ok, err = self:_project(entry, target)
  if not ok then
    self:_block(entry, err)
    return
  end
  entry.blocked = nil
  if not self:_persist(entry) then
    return
  end
  if entry.latest ~= entry.ack.text then
    self:_schedule(entry)
  elseif entry.refresh then
    entry.refresh = false
    self:_read(entry)
  else
    self:_finish_waiters(entry)
    self:_annotations(entry)
  end
end

function Workspace:_read(entry, base)
  if not active(self, entry) or entry.reading or entry.inflight then
    return
  end
  entry.reading = true
  local epoch = entry.epoch
  base = base or entry.ack.text
  self.opts.request('document.read', { document_id = entry.document_id }, function(err, snapshot)
    entry.reading = false
    if not active(self, entry) or epoch ~= entry.epoch then
      return
    end
    if err then
      self:_block(entry, error_text(err))
      return
    end
    self:_accept(entry, snapshot, base)
  end)
end

function Workspace:_send(entry, submitted)
  entry.inflight = submitted
  if not self:_persist(entry) then
    entry.inflight = nil
    return
  end
  self.opts.request('document.edit', submitted.params, function(err, snapshot)
    if not active(self, entry) or entry.inflight ~= submitted then
      return
    end
    entry.inflight = nil
    if submitted.epoch ~= entry.epoch then
      if snapshot then
        entry.remote = snapshot
      end
      self:_block(entry, 'The source buffer was reloaded before the edit receipt arrived; review before reconciling')
      return
    end
    if err then
      if err.code == 'stale_version' then
        entry.retry = nil
        self:_read(entry, submitted.base)
      else
        -- A transport failure may follow a durable commit. Reuse this exact
        -- operation ID on retry; never manufacture a second unknown operation.
        if err.code == 'transport_closed' then
          entry.retry = submitted
        end
        self:_block(entry, error_text(err))
      end
      return
    end
    entry.retry = nil
    self:_accept(entry, snapshot, submitted.target)
  end)
end

function Workspace:_flush(entry)
  if not active(self, entry) or not entry.ack then
    return
  end
  if not self:_persist(entry) then
    return
  end
  if entry.blocked or entry.inflight or entry.reading then
    return
  end
  local capture, err = buffers.capture(entry.buf, self.opts.root)
  if not capture or capture.path ~= entry.path then
    self:_block(entry, err or 'The buffer path changed')
    return
  end
  if entry.latest == entry.ack.text then
    if entry.refresh then
      entry.refresh = false
      self:_read(entry)
    else
      self:_finish_waiters(entry)
    end
    return
  end
  local submitted = {
    base = entry.ack.text,
    target = entry.latest,
    seq = entry.seq,
    epoch = entry.epoch,
    params = {
      op_id = operation_id(),
      document_id = entry.document_id,
      base_version = entry.ack.version,
      edits = text.edits(entry.ack.text, entry.latest),
      origin = 'editor:' .. buffers.editor_id,
    },
  }
  self:_send(entry, submitted)
end

function Workspace:attach(buf, callback)
  callback = callback or function(err)
    if err then
      self:_error(error_text(err))
    end
  end
  local existing = self.entries[buf]
  if existing and active(self, existing) then
    if existing.retry then
      existing.blocked = nil
      existing.waiters[#existing.waiters + 1] = callback
      self:_send(existing, existing.retry)
    elseif existing.blocked then
      callback({ code = 'workspace_paused', message = existing.blocked })
    else
      self:flush(buf, callback)
    end
    return
  end
  local capture, err = buffers.capture(buf, self.opts.root)
  if not capture then
    callback({ code = 'invalid_buffer', message = err })
    return
  end
  local initial = table.concat(capture.lines, '\n') .. (capture.endofline and '\n' or '')
  local entry = {
    buf = buf,
    path = capture.path,
    latest = initial,
    seq = 0,
    epoch = 1,
    active = true,
    waiters = { callback },
    tick = vim.api.nvim_buf_get_changedtick(buf),
  }
  entry.outbox = self.opts.outbox_dir .. '/' .. vim.fn.sha256(entry.path):sub(1, 24) .. '-' .. buffers.editor_id .. '.json'
  self.entries[buf] = entry
  local attached = vim.api.nvim_buf_attach(buf, false, {
    on_lines = function()
      if self.closed or self.entries[buf] ~= entry or not entry.active then
        return true
      end
      self:_observe(entry)
    end,
    on_reload = function()
      -- Neovim may report the buffer as temporarily unloaded in a reload
      -- callback; that transition itself is what invalidates this projection.
      if self.closed or self.entries[buf] ~= entry or not entry.active then
        return true
      end
      entry.epoch = entry.epoch + 1
      entry.seq = entry.seq + 1
      if self.shared then
        entry.blocked = 'External reload requires review'
        self:fence(entry)
      end
      entry.latest = text.from_buffer(buf)
      vim.schedule(function()
        if active(self, entry) then
          self:_block(entry, 'The buffer was reloaded; review the shared version before reconciling')
        end
      end)
    end,
    on_detach = function()
      entry.active = false
      entry.epoch = entry.epoch + 1
      vim.schedule(function()
        self:_persist(entry)
        self:_finish_waiters(entry, { code = 'detached', message = 'The source buffer was detached' })
      end)
    end,
  })
  if not attached then
    entry.active = false
    callback({ code = 'attach_failed', message = 'Cannot observe the source buffer' })
    return
  end
  if self.shared then
    self:register(entry)
    return
  end
  self.opts.request('document.open', { op_id = operation_id(), path = capture.path, text = initial }, function(open_error, snapshot)
    if not active(self, entry) then
      return
    end
    if open_error then
      self:_block(entry, error_text(open_error))
      return
    end
    entry.document_id, entry.ack = snapshot.document_id, snapshot
    if entry.epoch ~= 1 then
      entry.remote = snapshot
      self:_block(entry, 'The buffer was reloaded while attaching; review before reconciling')
      return
    end
    -- Opening an existing shared document never imports an old disk copy as a
    -- replacement. Dirty initial text needs explicit reconciliation instead.
    if not snapshot.created and snapshot.text ~= initial and vim.bo[buf].modified then
      entry.remote = snapshot
      self:_block(entry, 'The existing shared document differs from this dirty buffer')
      return
    end
    self:_message(
      'Shared document attached',
      entry.path .. '\n' .. entry.document_id .. '\nUse :TeammatesUndo / :TeammatesRedo for selective shared undo. Native undo remains a new buffer edit.'
    )
    self:_accept(entry, snapshot, initial)
  end)
end

function Workspace:flush(buf, callback)
  local entry = self.entries[buf]
  if not entry or not active(self, entry) then
    self:attach(buf, callback)
    return
  end
  self:_observe(entry)
  if entry.blocked then
    callback({ code = 'workspace_paused', message = entry.blocked })
    return
  end
  entry.waiters[#entry.waiters + 1] = callback
  self:_flush(entry)
end

function Workspace:_annotations(entry, bound)
  if not active(self, entry) or not entry.ack or entry.blocked or entry.inflight or entry.latest ~= entry.ack.text then
    return
  end
  if self.opts.semantic and not bound then
    self.opts.semantic:bind_all(function()
      self:_annotations(entry, true)
    end)
    return
  end
  local epoch, seq, version = entry.epoch, entry.seq, entry.ack.version
  self.opts.request('annotation.list', { document_id = entry.document_id }, function(err, result)
    if
      not active(self, entry)
      or epoch ~= entry.epoch
      or seq ~= entry.seq
      or entry.blocked
      or entry.inflight
      or entry.latest ~= entry.ack.text
      or entry.ack.version ~= version
    then
      return
    end
    if err then
      self:_message('Comment display unavailable', error_text(err))
      return
    end
    if result.version ~= version then
      entry.refresh = true
      self:_schedule(entry)
      return
    end
    entry.annotations = result.annotations or {}
    self:_clear(entry)
    local body = table.concat(vim.api.nvim_buf_get_lines(entry.buf, 0, -1, true), '\n')
    for _, annotation in ipairs(entry.annotations) do
      local resolved = resolution(annotation)
      local targets = resolved.targets or {}
      if
        #targets == 1
        and targets[1].document_id == entry.document_id
        and resolved.status ~= 'ambiguous'
        and resolved.status ~= 'deleted'
        and resolved.status ~= 'pending'
        and type(targets[1].start) == 'number'
        and type(targets[1]['end']) == 'number'
        and annotation.status ~= 'resolved'
      then
        local target = targets[1]
        local ok, sr, sc = pcall(text.point, body, math.min(target.start, #body))
        local good, er, ec = pcall(text.point, body, math.min(target['end'], #body))
        if ok and good then
          local label = vim.fn.strcharpart((annotation.body or ''):gsub('[\r\n]', ' '), 0, 90)
          if resolved.confidence == 'inferred' then
            label = '[inferred] ' .. label
          end
          pcall(vim.api.nvim_buf_set_extmark, entry.buf, self.namespace, sr, sc, {
            end_row = er,
            end_col = ec,
            right_gravity = true,
            end_right_gravity = false,
            invalidate = true,
            undo_restore = true,
            hl_group = 'TeammatesThread',
            virt_text = { { '  ◇ ' .. label, 'TeammatesThread' } },
            virt_text_pos = 'eol',
          })
        end
      end
    end
  end)
end

function Workspace:on_event(event)
  if event ~= 'workspace.changed' then
    return
  end
  for _, entry in pairs(self.entries) do
    if active(self, entry) and entry.ack then
      entry.refresh = true
      self:_schedule(entry)
    end
  end
end

function Workspace:disconnected(message)
  for _, entry in pairs(self.entries) do
    if active(self, entry) and entry.ack then
      self:_persist(entry)
      self:_clear(entry)
      entry.disconnected = message
      entry.refresh = true
    end
  end
end

function Workspace:comment(buf, body, range, callback)
  callback = callback
    or function(err, value)
      if err then
        self:_error(error_text(err))
      else
        self:_message('Comment created', value.annotation_id)
      end
    end
  local captured = text.from_buffer(buf)
  local start, finish = selected_range(buf, range)
  self:flush(buf, function(err, entry)
    if err then
      callback(err)
      return
    end
    local function create()
      if not active(self, entry) then
        callback({ code = 'detached', message = 'The source buffer was detached' })
        return
      end
      if entry.latest ~= captured then
        callback({
          code = 'selection_changed',
          message = 'The selected text changed before the comment was submitted; select it again',
        })
        return
      end
      self.opts.request('annotation.create', {
        op_id = operation_id(),
        document_id = entry.document_id,
        version = entry.ack.version,
        start = start,
        ['end'] = finish,
        body = body,
      }, function(create_error, annotation)
        if not create_error then
          self.last_annotation = annotation.annotation_id
          entry.refresh = true
          self:_schedule(entry)
        end
        callback(create_error, annotation)
      end)
    end
    if self.opts.semantic then
      self.opts.semantic:bind_all(create)
    else
      create()
    end
  end)
end

function Workspace:threads(buf)
  self:flush(buf, function(err, entry)
    if err then
      self:_error(error_text(err))
      return
    end
    local function list()
      self.opts.request('annotation.list', { document_id = entry.document_id }, function(list_error, result)
        if list_error then
          self:_error(error_text(list_error))
          return
        end
        self.last_threads = result.annotations or {}
        self:_message('Document threads', entry.path .. '\n' .. #self.last_threads .. ' threads')
        for _, thread in ipairs(self.last_threads) do
          local resolved = resolution(thread)
          local rows = {
            'Status: '
              .. (thread.status or 'open')
              .. ' · attachment: '
              .. (resolved.status or 'unknown')
              .. (resolved.confidence and (' · ' .. resolved.confidence) or ''),
            ui.author(thread.author or 'user') .. ': ' .. (thread.body or ''),
          }
          for _, target in ipairs(resolved.targets or {}) do
            rows[#rows + 1] = (target.path or target.document_id or 'Unknown document')
              .. (target.start and (' · bytes ' .. target.start .. '–' .. target['end']) or '')
          end
          if resolved.confidence == 'inferred' then
            rows[#rows + 1] = 'Confirm a selected source range with :TeammatesRebind ' .. thread.annotation_id
          end
          for _, reply in ipairs(thread.replies or {}) do
            rows[#rows + 1] = ui.author(reply.author or 'reply') .. ': ' .. (reply.body or '')
          end
          self:_message(thread.annotation_id, table.concat(rows, '\n'))
        end
        self.opts.open()
      end)
    end
    if self.opts.semantic then
      self.opts.semantic:bind_all(list)
    else
      list()
    end
  end)
end

function Workspace:rebind(buf, id, range)
  local captured = text.from_buffer(buf)
  local start, finish = selected_range(buf, range)
  self:flush(buf, function(err, entry)
    if err then
      self:_error(error_text(err))
      return
    end
    self.opts.request('annotation.read', { annotation_id = id }, function(read_error, annotation)
      if read_error then
        self:_error(error_text(read_error))
        return
      end
      if not active(self, entry) or entry.latest ~= captured or entry.latest ~= entry.ack.text then
        self:_error('The selected text changed before rebinding; select it again')
        return
      end
      self.opts.request('annotation.rebind', {
        op_id = operation_id(),
        annotation_id = id,
        document_id = entry.document_id,
        version = entry.ack.version,
        start = start,
        ['end'] = finish,
        supersedes = (annotation.resolution or {}).claim_ids or {},
        evidence = { kind = 'explicit_editor_selection' },
      }, function(bind_error)
        if bind_error then
          self:_error(error_text(bind_error))
          return
        end
        self:_message('Annotation binding confirmed', id .. '\n' .. entry.path)
        self:on_event('workspace.changed')
      end)
    end)
  end)
end

function Workspace:reply(id, body)
  self.opts.request('annotation.reply', { op_id = operation_id(), annotation_id = id, body = body }, function(err)
    if err then
      self:_error(error_text(err))
      return
    end
    self:_message('Reply saved', id)
    self:on_event('workspace.changed')
  end)
end

function Workspace:resolve(id, status)
  self.opts.request('annotation.set_status', { op_id = operation_id(), annotation_id = id, status = status or 'resolved' }, function(err, annotation)
    if err then
      self:_error(error_text(err))
      return
    end
    self:_message('Thread ' .. (annotation.status or 'updated'), id)
    self:on_event('workspace.changed')
  end)
end

function Workspace:undo(buf, redo)
  self:flush(buf, function(err, entry)
    if err then
      self:_error(error_text(err))
      return
    end
    local base = entry.ack.text
    local epoch = entry.epoch
    entry.reading = true
    self.opts.request(redo and 'document.redo' or 'document.undo', {
      op_id = operation_id(),
      document_id = entry.document_id,
    }, function(undo_error, snapshot)
      entry.reading = false
      if not active(self, entry) then
        return
      end
      if undo_error then
        if undo_error.code == 'transport_closed' then
          self:_block(entry, 'The selective undo receipt was lost; read and review the shared state before continuing')
        else
          self:_error(error_text(undo_error))
          self:_schedule(entry)
        end
        return
      end
      if entry.epoch ~= epoch then
        entry.remote = snapshot
        self:_block(entry, 'The buffer was reloaded during shared undo')
        return
      end
      self:_accept(entry, snapshot, base)
    end)
  end)
end

function Workspace:_flush_all(callback)
  local entries = {}
  for _, entry in pairs(self.entries) do
    if active(self, entry) then
      entries[#entries + 1] = entry
    end
  end
  local index = 0
  local function next_entry(err)
    if err then
      callback(err)
      return
    end
    index = index + 1
    if entries[index] then
      self:flush(entries[index].buf, next_entry)
    else
      callback()
    end
  end
  next_entry()
end

function Workspace:export(path)
  self:_flush_all(function(err)
    if err then
      self:_error(error_text(err))
      return
    end
    self.opts.request('workspace.export', {}, function(export_error, envelope)
      if export_error then
        self:_error(error_text(export_error))
        return
      end
      local fd, failure = uv.fs_open(path, 'wx', 384)
      if not fd then
        self:_error('Cannot create export file: ' .. tostring(failure) .. '. Choose a new filename.')
        return
      end
      local encoded = vim.json.encode(envelope) .. '\n'
      local wrote, write_error = uv.fs_write(fd, encoded, 0)
      uv.fs_fsync(fd)
      uv.fs_close(fd)
      if not wrote or wrote ~= #encoded then
        self:_error('Export file write failed: ' .. tostring(write_error))
        return
      end
      self.last_export = path
      self:_message('Workspace packet exported', path .. '\nExchange this file explicitly with another replica.')
    end)
  end)
end

function Workspace:import(path)
  local stat = uv.fs_stat(path)
  if not stat or stat.type ~= 'file' or stat.size > 16 * 1024 * 1024 then
    self:_error('Select a workspace packet file smaller than 16 MiB')
    return
  end
  local ok, envelope = pcall(function()
    return vim.json.decode(table.concat(vim.fn.readfile(path, 'b'), '\n'))
  end)
  if not ok then
    self:_error('Invalid workspace packet JSON')
    return
  end
  self:_flush_all(function(err)
    if err then
      self:_error(error_text(err))
      return
    end
    self.opts.request('workspace.import', { op_id = operation_id(), envelope = envelope }, function(import_error, result)
      if import_error then
        self:_error(error_text(import_error))
        return
      end
      self.last_import = { path = path, version = result.version }
      self:_message('Workspace packet imported', path .. '\nComments and document changes were merged. Imported assignments do not start agents.')
      self:on_event('workspace.changed')
    end)
  end)
end

function Workspace:reconcile(buf)
  local entry = self.entries[buf]
  if not entry or not active(self, entry) or not entry.blocked then
    self:_error('This buffer has no paused shared edit to reconcile')
    return
  end
  if entry.retry then
    self:attach(buf)
    return
  end
  self:_observe(entry)
  if not entry.reviewed_text then
    self:_error('Use :TeammatesRecover to review the shared version before explicit reconciliation')
    return
  end
  local intent, seq = entry.latest, entry.seq
  self.opts.request('document.read', { document_id = entry.document_id }, function(err, snapshot)
    if err then
      self:_error(error_text(err))
      return
    end
    if not active(self, entry) then
      return
    end
    if snapshot.path ~= entry.path then
      self:_error('The shared document path changed; reopen and attach ' .. snapshot.path)
      return
    end
    if entry.latest ~= intent or entry.seq ~= seq then
      self:_error('The buffer changed while preparing reconciliation; review and retry')
      return
    end
    if snapshot.text ~= entry.reviewed_text then
      entry.remote, entry.reviewed_text = snapshot, nil
      self:_error('The shared document changed since review; use :TeammatesRecover before reconciling')
      return
    end
    entry.ack, entry.remote, entry.blocked = snapshot, snapshot, nil
    entry.reviewed_text = nil
    self:_message('Explicit reconciliation', 'Submitting the current buffer against the latest shared revision: ' .. entry.path)
    self:_schedule(entry)
  end)
end

function Workspace:recover(buf)
  local entry = self.entries[buf]
  if entry and entry.remote then
    self.opts.request('document.read', { document_id = entry.document_id }, function(err, snapshot)
      if err then
        self:_error(error_text(err))
        return
      end
      if not active(self, entry) then
        return
      end
      entry.remote, entry.reviewed_text = snapshot, snapshot.text
      self.opts.review_text(entry.path, entry.latest, snapshot.text)
    end)
    return
  end
  local paths = vim.fn.globpath(self.opts.outbox_dir, '*.json', false, true)
  if #paths == 0 then
    self:_message('Pending edits', 'There are no preserved editor edits.')
    return
  end
  vim.ui.select(paths, { prompt = 'Preserved editor changes' }, function(path)
    if not path then
      return
    end
    local ok, saved = pcall(function()
      return vim.json.decode(table.concat(vim.fn.readfile(path, 'b'), '\n'))
    end)
    if not ok or saved.format ~= 'teammates-editor-pending-v1' then
      self:_error('Invalid pending-edit journal')
      return
    end
    self.opts.review_text(saved.path, saved.text, saved.base.text)
    self:_message(
      'Preserved editor changes',
      saved.path
        .. '\nJournal: '
        .. path
        .. '\nCopy the intended text into its source buffer, review the shared version, then use :TeammatesReconcile if it is paused.'
    )
  end)
end

function Workspace:status()
  local result = {
    documents = {},
    last_annotation = self.last_annotation,
    last_export = self.last_export,
    last_import = self.last_import,
    threads = vim.deepcopy(self.last_threads),
    namespace = self.namespace,
  }
  for buf, entry in pairs(self.entries) do
    result.documents[buf] = {
      document_id = entry.document_id,
      path = entry.path,
      seq = entry.seq,
      version = entry.ack and entry.ack.version,
      pending = entry.inflight ~= nil or (entry.ack and entry.latest ~= entry.ack.text),
      blocked = entry.blocked,
      active = active(self, entry),
      outbox = entry.outbox,
      annotations = vim.deepcopy(entry.annotations or {}),
    }
  end
  return result
end

function Workspace:close()
  for _, entry in pairs(self.entries) do
    self:_persist(entry)
    self:_clear(entry)
  end
  self.closed = true
  pcall(vim.api.nvim_del_augroup_by_id, self.group)
end

Workspace.selected_range = selected_range
Workspace.active = active
Workspace.operation_id = operation_id
Workspace.resolution = resolution
return Workspace
