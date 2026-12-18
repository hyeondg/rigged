local Transport = {}
Transport.__index = Transport

local function call(fn, ...)
  if fn then
    local ok, err = pcall(fn, ...)
    if not ok then
      vim.schedule(function()
        vim.notify('Teammates callback: ' .. tostring(err), vim.log.levels.ERROR)
      end)
    end
  end
end

function Transport.new(opts)
  return setmetatable({
    socket = opts.socket,
    thread_id = opts.thread_id,
    cmd = assert(opts.cmd or opts.socket, 'sidecar command is required'),
    on_event = opts.on_event,
    on_error = opts.on_error,
    on_exit = opts.on_exit,
    max_frame = opts.max_frame or 8 * 1024 * 1024,
    pending = {},
    next_id = 0,
    partial = '',
    closed = false,
    process = nil,
  }, Transport)
end

function Transport:_finish(message)
  if self.closed then
    return
  end
  self.closed = true
  if self.automation then
    self.automation:stop()
  end
  if self.pipe and not self.pipe:is_closing() then
    self.pipe:close()
  end
  local pending = self.pending
  self.pending = {}
  for _, callback in pairs(pending) do
    call(callback, { code = 'transport_closed', message = message }, nil)
  end
  call(self.on_exit, message)
end

function Transport:_protocol_error(message)
  call(self.on_error, message)
  self:_finish(message)
  if self.process and not self.socket then
    pcall(self.process.kill, self.process, 15)
  end
end

function Transport:_frame(line)
  local ok, frame = pcall(vim.json.decode, line)
  if not ok or type(frame) ~= 'table' or frame.v ~= 1 then
    self:_protocol_error('Invalid sidecar protocol frame')
    return
  end
  if type(frame.id) == 'string' then
    local callback = self.pending[frame.id]
    if callback then
      self.pending[frame.id] = nil
      local err = frame.error ~= vim.NIL and frame.error or nil
      call(callback, err, frame.result)
    end
  elseif type(frame.event) == 'string' then
    call(self.on_event, frame.event, frame.data)
  else
    self:_protocol_error('Sidecar frame has neither a request ID nor an event')
  end
end

-- stdout reads are byte fragments, including fragments inside a UTF-8 character.
-- Decode only after a complete JSON line has arrived.
function Transport:_on_data(data)
  if self.closed or not data then
    return
  end
  self.partial = self.partial .. data
  while not self.closed do
    local newline = self.partial:find('\n', 1, true)
    if not newline then
      if #self.partial > self.max_frame then
        self:_protocol_error('Sidecar frame exceeds the size limit')
      end
      return
    end
    if newline - 1 > self.max_frame then
      self:_protocol_error('Sidecar frame exceeds the size limit')
      return
    end
    local line = self.partial:sub(1, newline - 1)
    self.partial = self.partial:sub(newline + 1)
    if line ~= '' then
      self:_frame(line)
    end
  end
end

function Transport:start()
  if self.socket then
    local pipe = (vim.uv or vim.loop).new_pipe(false)
    self.pipe = pipe
    local backlog = {}
    self.process = {
      write = function(_, line)
        if backlog then
          table.insert(backlog, line)
        else
          assert(pipe:write(line))
        end
      end,
    }
    pipe:connect(
      self.socket,
      vim.schedule_wrap(function(err)
        if self.closed then
          return
        end
        if err then
          self:_finish(tostring(err))
          return
        end
        pipe:read_start(vim.schedule_wrap(function(failure, data)
          if failure or not data then
            self:_finish(failure or 'Endpoint disconnected')
          else
            self:_on_data(data)
          end
        end))
        for _, line in ipairs(backlog) do
          pipe:write(line)
        end
        backlog = nil
      end)
    )
    return true
  end
  local ok, process = pcall(vim.system, self.cmd, {
    stdin = true,
    stdout = function(err, data)
      vim.schedule(function()
        if err then
          self:_protocol_error('Sidecar stdout: ' .. tostring(err))
        elseif data then
          self:_on_data(data)
        end
      end)
    end,
    stderr = function(err, data)
      if err or (data and data ~= '') then
        vim.schedule(function()
          call(self.on_error, err or data)
        end)
      end
    end,
  }, function(result)
    vim.schedule(function()
      local message = ('Sidecar exited (code %s, signal %s)'):format(result.code, result.signal)
      if self.partial ~= '' then
        message = message .. '; an incomplete protocol frame was discarded'
      end
      self:_finish(message)
    end)
  end)
  if not ok then
    self:_finish('Cannot start sidecar: ' .. tostring(process))
    return nil, tostring(process)
  end
  self.process = process
  return true
end

local execution = {
  actor = true,
  agent = true,
  buffer = true,
  permission = true,
  proposal = true,
  responsibility = true,
  run = true,
  session = true,
  task = true,
  ['annotation.assign'] = true,
  ['document.capture'] = true,
  ['memory.search'] = true,
}

function Transport:request(method, params, callback)
  if self.automation then
    local family = method:match('^([^.]+)%.')
    if family == 'agent' or family == 'actor' or family == 'permission' or family == 'responsibility' or family == 'task' or method == 'annotation.assign' then
      return self.automation:request(method, params, callback)
    end
    if family == 'integration' then
      params = vim.tbl_extend('force', params or {}, { review_drafts = true })
    elseif execution[method] or execution[family] then
      call(callback, { code = 'unknown_method', message = 'Unsupported automation operation' }, nil)
      return nil
    end
  end
  if self.agent_tasks == false and (execution[method] or execution[method:match('^([^.]+)%.')]) then
    call(callback, {
      code = 'agent_configuration',
      message = 'This owner only synchronizes workspaces. Connect your ACP client directly to the agent.',
    }, nil)
    return nil
  end
  if self.closed or not self.process then
    call(callback, { code = 'transport_closed', message = 'Sidecar is not running' }, nil)
    return nil
  end
  self.next_id = self.next_id + 1
  local id = 'request-' .. self.next_id
  if not params or next(params) == nil then
    params = vim.empty_dict()
  end
  if self.thread_id then
    if params.thread_id and params.thread_id ~= self.thread_id then
      call(callback, { code = 'thread_mismatch', message = 'The request belongs to a different Thread' }, nil)
      return nil
    end
    params = vim.tbl_extend('force', params, { thread_id = self.thread_id })
  end
  local ok, encoded = pcall(vim.json.encode, {
    v = 1,
    id = id,
    method = method,
    params = params,
  })
  if not ok or #encoded > self.max_frame then
    call(callback, { code = 'invalid_request', message = 'Request cannot be encoded within the frame limit' }, nil)
    return nil
  end
  self.pending[id] = callback or function() end
  local written, err = pcall(self.process.write, self.process, encoded .. '\n')
  if not written then
    self:_protocol_error('Cannot write to sidecar: ' .. tostring(err))
    return nil
  end
  return id
end

function Transport:stop()
  self:_finish('Sidecar connection closed')
  if self.process and not self.socket then
    pcall(self.process.write, self.process, nil)
    pcall(self.process.kill, self.process, 15)
  end
end

return Transport
