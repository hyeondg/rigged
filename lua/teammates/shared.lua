-- Endpoint mode keeps the existing buffer leases, UI and guarded projector.
local Workspace = require('teammates.workspace')
local text = require('teammates.text')
local uv = vim.uv or vim.loop
local uuid, active = Workspace.operation_id, Workspace.active
local Shared = {}

local function persist(self)
  if self.closed or self.failed then
    return false
  end
  local ok, err = pcall(function()
    local data = vim.json.encode(self.shared)
    local tmp = self.file .. '.tmp'
    local fd = assert(uv.fs_open(tmp, 'w', 384))
    local n = uv.fs_write(fd, data, 0)
    local synced = uv.fs_fsync(fd)
    uv.fs_close(fd)
    assert(synced and n == #data, 'Incomplete journal write')
    assert(uv.fs_rename(tmp, self.file))
    local dir = assert(uv.fs_open(self.opts.outbox_dir, 'r', 0))
    assert(uv.fs_fsync(dir))
    uv.fs_close(dir)
  end)
  if not ok then
    self.failed = tostring(err)
    vim.schedule(function()
      self:_error('Journal failed, delivery paused: ' .. self.failed)
    end)
  end
  return ok
end

function Shared:enroll(hello, registry)
  local s = self.shared
  if
    s.thread_id ~= hello.thread_id
    or (s.thread_id and not vim.tbl_contains(hello.capabilities or {}, 'thread_tree'))
    or not vim.tbl_contains(hello.capabilities or {}, 'automatic_sync')
    or not vim.tbl_contains(hello.capabilities or {}, 'edit_local')
    or (s.workspace and s.workspace ~= hello.workspace_id)
    or (s.stream and s.stream ~= hello.stream_id)
  then
    return false
  end
  s.workspace, s.stream = hello.workspace_id, hello.stream_id
  s.agents = registry and registry.agents or {}
  return persist(self)
end

function Shared:available(head)
  local s = self.shared
  if self.closed or self.failed or head.stream_id ~= s.stream then
    return
  end
  if self.catching then
    self.next_head = head
    return
  end
  if s.cursor and head.sequence < s.cursor then
    return
  end
  local client = self.client
  if client and s.cursor and s.cursor < head.sequence then
    self.catching = true
    client:request('workspace.changes', { stream_id = s.stream, after = s.cursor }, function(err, page)
      if self.client ~= client or self.closed then
        return
      end
      self.catching = false
      if err and err.code == 'transport_closed' then
        return
      end
      local after = s.cursor
      for _, event in ipairs(page and page.events or {}) do
        if event.sequence ~= after + 1 then
          break
        end
        after = event.sequence
      end
      -- A gap forces a full refresh. A receipt never advances this cursor.
      s.cursor = after == s.cursor and head.sequence or after
      if not persist(self) then
        return
      end
      local target = self.next_head or head
      self.next_head = nil
      if target.sequence > s.cursor then
        self:available(target)
      else
        self:on_event('workspace.changed')
      end
    end)
    return
  end
  s.cursor = head.sequence
  if persist(self) then
    self:on_event('workspace.changed')
  end
end

function Shared:connected(client)
  self.client = client
  self:_message('Shared endpoint connected', 'Selective undo resets on server restart. Use :TeammatesUndo or :TeammatesRedo.')
  client:request('workspace.subscribe', {}, function(err, head)
    if self.client ~= client or err then
      return
    end
    self:available(head)
    self:pump()
  end)
end

function Shared:disconnected()
  self.client, self.sending, self.catching, self.next_head = nil, nil, nil, nil
  for _, entry in pairs(self.entries) do
    entry.reading = false
  end
end

function Shared:fence(entry)
  local d = self.shared.docs[entry.path]
  if d then
    d.blocked = entry.blocked
  end
  persist(self)
end

function Shared:_persist(entry)
  if entry.blocked then
    self:fence(entry)
  end
  return persist(self)
end

function Shared:close()
  if self.closed then
    return
  end
  Workspace.close(self)
  uv.fs_close(self.lock)
end

function Shared:register(entry)
  local s, path = self.shared, entry.path
  local d = s.docs[path]
  entry.outbox = self.file
  if not d then
    local id = uuid()
    d = { seq = 0, text = entry.latest, dependency = id }
    s.docs[path] = d
    self:queue('document.open', { op_id = id, path = path, text = d.text }, path)
  else
    entry.document_id, entry.ack, entry.remote = d.id, d.base, d.base
    if d.blocked or (d.text ~= entry.latest and vim.bo[entry.buf].modified) then
      self:_block(entry, d.blocked or 'Dirty buffer differs from the journal')
      return
    end
    if entry.latest ~= d.text then
      local ok, err = self:_project(entry, d.text)
      if not ok then
        self:_block(entry, err)
        return
      end
    end
  end
  entry.refresh = true
  self:_schedule(entry)
end

function Shared:queue(method, params, path, callback, source, dependency)
  if self.closed or self.failed then
    self:_error('Journal unavailable')
    return
  end
  local s = self.shared
  local id = params.op_id or uuid()
  params.op_id = id
  if callback then
    self.callbacks[id] = callback
  end
  table.insert(s.queue, { method = method, params = params, path = path, source = source, dependency = dependency })
  if params.body then
    local mentions = {}
    for position, agent in params.body:gmatch('()@([%w_%-]+)') do
      if position == 1 or not params.body:sub(position - 1, position - 1):match('[%w_@]') then
        mentions[agent] = true
      end
    end
    for _, agent in ipairs(s.agents or {}) do
      if mentions[agent] then
        table.insert(s.queue, { method = 'jobs.assign', dependency = id, params = { op_id = uuid(), mode = 'review', agent_id = agent } })
      end
    end
  end
  if persist(self) then
    vim.schedule(function()
      self:pump()
    end)
  end
end

function Shared:record(entry)
  local d = self.shared.docs[entry.path]
  if not d or d.blocked or d.text == entry.latest then
    return
  end
  local before, dependency, version = d.text, d.dependency, d.version
  d.seq, d.text, d.dependency, d.version = d.seq + 1, entry.latest, uuid(), nil
  self:queue('document.edit_local', {
    op_id = d.dependency,
    sequence = d.seq,
    before_hash = vim.fn.sha256(before),
    after_hash = vim.fn.sha256(d.text),
    edits = text.edits(before, d.text),
    base_version = version,
  }, entry.path, nil, nil, dependency)
end

function Shared:pump()
  if self.closed or self.failed or self.sending or not self.client or self.paused then
    return
  end
  local s, client = self.shared, self.client
  local item = s.queue[1]
  if not item then
    for _, e in pairs(self.entries) do
      if active(self, e) then
        self:_schedule(e)
      end
    end
    return
  end
  if item.method == 'annotation.assign' then
    item.method = 'jobs.assign'
  end
  local d = item.path and s.docs[item.path]
  if d and d.blocked then
    return
  end
  if not item.request then
    local p = vim.deepcopy(item.params)
    if d and item.method ~= 'document.open' then
      p.document_id = d.id
    end
    if item.dependency then
      local prev = s.receipts[item.dependency]
      if item.method == 'jobs.assign' then
        p.annotation_id = prev.annotation_id
      elseif prev.authored_version then
        p.previous_op = item.dependency
      else
        p.base_version = prev.version
      end
    end
    local src = item.source
    if src then
      local r = src.dependency and s.receipts[src.dependency]
      p.version = r and (r.authored_version or r.version) or src.version
      p.start, p['end'], p.quote, p.source_hash = src.start, src['end'], src.quote, src.hash
    end
    item.request = p
    if not persist(self) then
      return
    end
  end
  self.sending = item
  client:request(item.method, item.request, function(err, result)
    if self.closed or self.client ~= client then
      return
    end
    self.sending = nil
    if
      err
      and (
        err.code == 'undo_unavailable'
        or (
          item.method == 'jobs.assign'
          and (err.code == 'agent_configuration' or err.code == 'unknown_agent' or err.code == 'unresolved_target' or err.code == 'permission_denied')
        )
      )
    then
      -- Definitive rejections cannot become effects. Preserve them for review
      -- without starving unrelated text or resubmitting a mention.
      s.receipts[item.params.op_id] = { rejected = err, request = item.request }
      self.callbacks[item.params.op_id] = nil
      table.remove(s.queue, 1)
      if persist(self) then
        self:pump()
      end
      self:_error(err.message)
      return
    end
    if err then
      if err.code ~= 'transport_closed' then
        self.paused = err.message
        self:_error(err.message)
      end
      return
    end
    local id = item.params.op_id
    if item.method == 'document.open' then
      d.id, d.base = result.document_id, result
      for _, e in pairs(self.entries) do
        if e.path == item.path then
          e.document_id, e.ack, e.remote = d.id, result, result
        end
      end
      if item.params.text ~= result.text or #result.path_candidates ~= 1 then
        d.blocked = 'Registration differs from local seed; review both versions'
        for _, e in pairs(self.entries) do
          if e.path == item.path and active(self, e) then
            self:_block(e, d.blocked)
          end
        end
        persist(self)
        return
      end
    end
    s.receipts[id] = { version = result.version, authored_version = result.authored_version, annotation_id = result.annotation_id, task_id = result.id }
    if d and d.dependency == id then
      d.version, d.dependency = result.authored_version or result.version, nil
    end
    table.remove(s.queue, 1)
    if not persist(self) then
      return
    end
    if result.annotation_id then
      self.last_annotation = result.annotation_id
    end
    local cb = self.callbacks[id]
    self.callbacks[id] = nil
    if cb then
      cb(nil, result)
    end
    for _, e in pairs(self.entries) do
      e.refresh = true
    end
    self:pump()
  end)
end

function Shared:_flush(e)
  if e.blocked or self.failed or not self.client or e.reading then
    return
  end
  if #self.shared.queue > 0 then
    self:pump()
    return
  end
  if not e.document_id then
    return
  end
  if not e.refresh then
    self:_finish_waiters(e)
    return
  end
  local client, seq, epoch, cursor = self.client, e.seq, e.epoch, self.shared.cursor
  e.reading, e.refresh = true, false
  client:request('document.read', { document_id = e.document_id }, function(err, view)
    if self.client ~= client or not active(self, e) then
      return
    end
    e.reading = false
    if err then
      if err.code ~= 'transport_closed' then
        self:_block(e, err.message)
      end
      return
    end
    if e.blocked or epoch ~= e.epoch then
      return
    end
    if e.seq ~= seq or #self.shared.queue > 0 then
      e.refresh = true
      self:_schedule(e)
      return
    end
    if view.retired or view.path ~= e.path or #view.path_candidates ~= 1 then
      self:_block(e, 'Path moved or ambiguous')
      return
    end
    local ok, why = self:_project(e, view.text)
    if not ok then
      self:_block(e, why)
      return
    end
    local d = self.shared.docs[e.path]
    d.base, d.version, d.text, d.dependency, d.projected = view, view.version, view.text, nil, cursor
    e.ack, e.remote = view, view
    if not persist(self) then
      return
    end
    if e.refresh then
      self:_schedule(e)
    else
      self:_finish_waiters(e)
      self:_annotations(e, true)
    end
  end)
end

function Shared:freeze(buf, range)
  local e = self.entries[buf]
  if not e or not active(self, e) then
    self:attach(buf)
    e = self.entries[buf]
  end
  if not e or e.blocked then
    self:_error('Attach and reconcile the buffer first')
    return
  end
  self:_observe(e)
  local a, b = Workspace.selected_range(buf, range)
  if a < 0 or b > #e.latest or a >= b then
    self:_error('Select nonempty text')
    return
  end
  local d = self.shared.docs[e.path]
  return {
    path = e.path,
    dependency = d.dependency,
    version = d.version,
    seq = d.seq,
    text = d.text,
    hash = vim.fn.sha256(d.text),
    start = a,
    ['end'] = b,
    quote = d.text:sub(a + 1, b),
  }
end

function Shared:post(src, body)
  self:queue('annotation.create', { body = body }, src.path, nil, src)
end

function Shared:reply(id, body)
  self:queue('annotation.reply', { annotation_id = id, body = body })
end

local function observed(self, id)
  for _, e in pairs(self.entries) do
    for _, a in ipairs(e.annotations or {}) do
      if a.annotation_id == id then
        return a
      end
    end
  end
  for _, a in ipairs(self.last_threads) do
    if a.annotation_id == id then
      return a
    end
  end
  self:_error('Read this thread before changing it')
end

function Shared:resolve(id, status)
  local a = observed(self, id)
  if a then
    self:queue('annotation.set_status', { annotation_id = id, status = status or 'resolved', observed_version = a.version })
  end
end

function Shared:rebind(buf, id, range)
  local a, src = observed(self, id), self:freeze(buf, range)
  if a and src then
    self:queue('annotation.rebind', { annotation_id = id, observed_version = a.version, supersedes = a.resolution.claim_ids }, src.path, nil, src)
  end
end

function Shared:undo(buf, redo)
  local e = self.entries[buf]
  if e and not e.blocked then
    self:queue(redo and 'document.redo' or 'document.undo', {}, e.path)
  end
end

function Shared:status()
  local result = Workspace.status(self)
  result.queued, result.cursor, result.error = #self.shared.queue, self.shared.cursor, self.failed or self.paused
  result.journal = self.file
  return result
end

function Shared:reconcile(buf)
  local entry = self.entries[buf]
  if not entry or not entry.blocked or not entry.reviewed_text then
    self:_error('Review with :TeammatesRecover first')
    return
  end
  local s, d = self.shared, self.shared.docs[entry.path]
  local item = s.queue[1]
  if item and (item.method ~= 'document.open' or item.path ~= entry.path or #s.queue > 1) then
    self:_error('Pending work requires manual review; journal retained at ' .. self.file)
    return
  end
  if not self.client then
    self:_error('Reconnect first')
    return
  end
  self.client:request('document.read', { document_id = d.id }, function(err, view)
    if err or not active(self, entry) or view.retired or view.text ~= entry.reviewed_text or view.path ~= entry.path or #view.path_candidates ~= 1 then
      self:_error('Refresh the shared version before reconciling')
      return
    end
    if item then
      table.remove(s.queue, 1)
    end
    d.base, d.version, d.dependency, d.blocked, d.text = view, view.version, nil, nil, view.text
    entry.ack, entry.remote, entry.blocked, entry.reviewed_text = view, view, nil, nil
    entry.latest = text.from_buffer(buf)
    self:record(entry)
    if persist(self) then
      entry.refresh = true
      self:pump()
    end
  end)
end

local function install(ws, opts)
  for k, v in pairs(Shared) do
    ws[k] = v
  end
  ws.file = ws.opts.outbox_dir .. (opts.thread_id and '/shared-v2-' .. opts.thread_id .. '.journal' or '/shared-v2.journal')
  ws.callbacks = {}
  local ffi = require('ffi')
  ffi.cdef('int flock(int fd, int operation);')
  ws.lock = assert(uv.fs_open(ws.file .. '.lock', 'a', 384))
  if ffi.C.flock(ws.lock, 6) ~= 0 then -- LOCK_EX | LOCK_NB
    uv.fs_close(ws.lock)
    error('Teammates journal locked: ' .. ws.file)
  end
  local ok, reason = pcall(function()
    if uv.fs_stat(ws.file) then
      ws.shared = vim.json.decode(table.concat(vim.fn.readfile(ws.file, 'b'), '\n'))
      assert(
        ws.shared.format == 2 and ws.shared.root == ws.opts.root and ws.shared.endpoint == opts.socket and ws.shared.thread_id == opts.thread_id,
        'Wrong Teammates journal'
      )
    else
      ws.shared = {
        format = 2,
        root = ws.opts.root,
        endpoint = opts.socket,
        thread_id = opts.thread_id,
        workspace = opts.workspace_id,
        client = uuid(),
        docs = {},
        receipts = {},
        queue = {},
      }
    end
    local function checkout()
      local r = vim.system({ 'git', '-C', ws.opts.root, 'rev-parse', '--verify', 'HEAD' }, { text = true }):wait()
      return r.code == 0 and r.stdout or nil
    end
    local function check()
      if ws.closed then
        return
      end
      local current = checkout()
      if ws.shared.branch and current ~= ws.shared.branch then
        ws.paused = 'Checkout changed. Review the journal before resuming.'
        for _, e in pairs(ws.entries) do
          if active(ws, e) then
            ws:_block(e, ws.paused)
          end
        end
      else
        ws.shared.branch = current
      end
    end
    check()
    vim.api.nvim_create_autocmd({ 'FocusGained', 'BufEnter', 'DirChanged' }, { group = ws.group, callback = check })
    ws.opts.semantic = nil
    assert(persist(ws))
  end)
  if not ok then
    uv.fs_close(ws.lock)
    ws.closed = true
    error(reason)
  end
end

return { install = install }
