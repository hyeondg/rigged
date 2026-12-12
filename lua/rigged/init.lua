local M = {}
local Transport = require('rigged.transport')
local buffers = require('rigged.buffers')
local ui = require('rigged.ui')
local uv = vim.uv or vim.loop
local state = {
  opts = nil,
  ready = false,
  connecting = false,
  waiters = {},
  runs = {},
  fences = {},
  cancel_sent = {},
  proposals = {},
  applying = {},
}

local function error_text(err)
  return type(err) == 'table' and tostring(err.message or err.code) or tostring(err)
end

local function terminal(status)
  return status == 'completed' or status == 'failed' or status == 'cancelled' or status == 'interrupted'
end

local function newer(left, right)
  if #left ~= #right then
    return #left > #right
  end
  return left > right
end

local function remember_run(run)
  if not run or type(run.id) ~= 'string' then
    return
  end
  local old = state.runs[run.id]
  if old and (newer(old.generation, run.generation)
      or (old.generation == run.generation and terminal(old.status) and not terminal(run.status))) then
    return
  end
  state.runs[run.id] = run
  if run.status == 'cancelled' or run.status == 'interrupted' then
    state.fences[run.id] = true
  end
  if terminal(run.status) and state.active_run == run.id then
    state.active_run = nil
  end
end

local cancel_run

local function notification(event, data)
  if event == 'run.started' then
    remember_run(data)
    if not state.fences[data.id] then
      state.active_run = data.id
    end
    ui.message('Run started', data.id .. '\n' .. data.provider .. ' / ' .. data.model)
    if state.starting and state.starting.cancelled then
      cancel_run(data.id)
    end
  elseif event == 'run.proposal' then
    state.proposals[data.id] = data
    if state.session and state.session.id == data.session_id then
      state.latest_proposal = data.id
      ui.proposal(data)
    end
  elseif event == 'run.completed' then
    remember_run(data)
    if type(data.answer) == 'string' then
      ui.message('Assistant', data.answer)
    end
  elseif event == 'run.cancelled' then
    remember_run(data)
    state.fences[data.id] = true
    ui.message('Run cancelled', data.id)
  elseif event == 'run.failed' then
    local run = state.runs[data.run_id]
    if run then
      run.status = 'failed'
    end
    if state.active_run == data.run_id then
      state.active_run = nil
    end
    ui.error(data.message)
  elseif event == 'tool.called' then
    local ok, args = pcall(vim.json.encode, data.arguments)
    ui.message('Tool · ' .. data.name, ok and args or '')
  elseif event == 'tool.result' then
    local ok, result = pcall(vim.json.encode, data.result)
    ui.message('Tool result · ' .. data.name, ok and result or '')
  end
end

function M.setup(opts)
  opts = opts or {}
  if vim.fn.has('nvim-0.10') ~= 1 then
    error('Rigged requires Neovim 0.10 or newer')
  end
  if state.client then
    state.shutting_down = true
    state.client:stop()
  end
  local root = opts.root
  if not root then
    local ok, found = pcall(vim.fs.root, 0, '.git')
    root = ok and found or nil
  end
  root = root or uv.cwd()
  root = uv.fs_realpath(root)
  if not root then
    error('Rigged project root must be an existing directory')
  end
  root = vim.fs.normalize(root)
  local db = opts.db or (vim.fn.stdpath('state') .. '/rigged/' .. vim.fn.sha256(root):sub(1, 24) .. '.sqlite3')
  db = vim.fn.fnamemodify(db, ':p')
  vim.fn.mkdir(vim.fn.fnamemodify(db, ':h'), 'p')
  local provider = opts.provider or 'openai'
  if provider ~= 'openai' and provider ~= 'mock' then
    error('Rigged provider must be openai or explicitly mock')
  end
  state.opts = {
    root = root,
    db = db,
    cmd = opts.cmd or { opts.binary or 'rigged', 'serve', '--db', db, '--root', root },
    provider = provider,
    model = opts.model or 'gpt-4.1-mini',
    mock_replacement_lines = opts.mock_replacement_lines,
    mock_delay_ms = opts.mock_delay_ms,
  }
  state.client, state.session, state.active_run, state.starting = nil, nil, nil, nil
  state.ready, state.connecting = false, false
  state.shutting_down = false
  state.waiters, state.runs, state.fences, state.cancel_sent = {}, {}, {}, {}
  state.proposals, state.applying, state.latest_proposal = {}, {}, nil
  local group = vim.api.nvim_create_augroup('RiggedLifecycle', { clear = true })
  vim.api.nvim_create_autocmd('VimLeavePre', {
    group = group,
    callback = function()
      state.shutting_down = true
      if state.client then
        state.client:stop()
      end
    end,
  })
  return M
end

local function ensure_setup()
  if not state.opts then
    M.setup()
  end
end

local function finish_connect(err)
  state.connecting = false
  local waiters = state.waiters
  state.waiters = {}
  for _, callback in ipairs(waiters) do
    callback(err, state.client)
  end
end

local function service(callback)
  ensure_setup()
  if state.ready and state.client and not state.client.closed then
    callback(nil, state.client)
    return
  end
  table.insert(state.waiters, callback)
  if state.connecting then
    return
  end
  state.connecting = true
  local client
  client = Transport.new({
    cmd = state.opts.cmd,
    on_event = notification,
    on_error = function(message)
      ui.message('Sidecar diagnostic', message)
    end,
    on_exit = function(message)
      if state.client ~= client then
        return
      end
      state.ready = false
      for id, _ in pairs(state.runs) do
        state.fences[id] = true
      end
      state.active_run = nil
      if not state.shutting_down then
        ui.message('Sidecar connection closed', message .. '\nSaved sessions can be reopened with :RiggedSessions.')
      end
      if state.connecting then
        finish_connect({ code = 'transport_closed', message = message })
      end
    end,
  })
  state.client = client
  local started = client:start()
  if not started then
    return
  end
  client:request('hello', {}, function(err, hello)
    if err then
      finish_connect(err)
      return
    end
    if hello.protocol_version ~= 1 or vim.fs.normalize(hello.root) ~= state.opts.root then
      finish_connect({ code = 'wrong_service', message = 'Sidecar protocol or project root does not match this editor' })
      client:stop()
      return
    end
    state.ready = true
    finish_connect(nil)
  end)
end

local function request(method, params, callback)
  service(function(err, client)
    if err then
      callback(err)
      return
    end
    client:request(method, params, callback)
  end)
end

local function source_buffer()
  local current = vim.api.nvim_get_current_buf()
  if vim.bo[current].buftype == '' and vim.api.nvim_buf_get_name(current) ~= '' then
    state.source_buf = current
  end
  return state.source_buf
end

function M.open()
  ensure_setup()
  source_buffer()
  ui.open()
end

function M.ask(prompt)
  ensure_setup()
  if type(prompt) ~= 'string' or prompt:match('^%s*$') then
    vim.ui.input({ prompt = 'Rigged prompt: ' }, function(value)
      if value and not value:match('^%s*$') then
        M.ask(value)
      end
    end)
    return
  end
  if state.starting or state.active_run then
    ui.error('A run is active; cancel it or wait before starting another')
    return
  end
  local buf = source_buffer()
  if not buf then
    ui.error('Select a named file buffer before asking Rigged')
    return
  end
  local start = { cancelled = false }
  state.starting = start
  ui.open()
  ui.message('User', prompt)
  local function fail(err)
    if state.starting == start then
      state.starting = nil
    end
    ui.error(error_text(err))
  end
  local function begin(session)
    if start.cancelled then
      if state.starting == start then state.starting = nil end
      return
    end
    local capture, capture_error = buffers.capture(buf, state.opts.root)
    if not capture then
      fail(capture_error)
      return
    end
    capture.session_id = session.id
    request('buffer.capture', capture, function(err, snapshot)
      if err then fail(err); return end
      if start.cancelled then
        if state.starting == start then state.starting = nil end
        return
      end
      local params = {
        session_id = session.id,
        snapshot_id = snapshot.id,
        prompt = prompt,
        provider = state.opts.provider,
        model = state.opts.model,
      }
      if state.opts.provider == 'mock' then
        params.mock_replacement_lines = state.opts.mock_replacement_lines
        params.mock_delay_ms = state.opts.mock_delay_ms
      end
      request('run.start', params, function(run_error, run)
        if run_error then fail(run_error); return end
        remember_run(run)
        if state.starting == start then state.starting = nil end
        if start.cancelled then
          cancel_run(run.id)
        elseif not terminal(state.runs[run.id].status) and not state.fences[run.id] then
          state.active_run = run.id
        end
      end)
    end)
  end
  if state.session then
    begin(state.session)
  else
    request('session.open', { title = prompt:sub(1, 80) }, function(err, session)
      if err then fail(err); return end
      state.session = session
      ui.message('Session', session.id)
      begin(session)
    end)
  end
end

function M.sessions()
  request('session.list', {}, function(err, result)
    if err then ui.error(error_text(err)); return end
    local choices = { { id = '', title = 'Create a new session' } }
    for _, session in ipairs(result.sessions) do table.insert(choices, session) end
    vim.ui.select(choices, {
      prompt = 'Rigged sessions',
      format_item = function(item)
        return item.title .. (item.id ~= '' and ('  [' .. item.id .. ']') or '')
      end,
    }, function(choice)
      if not choice then return end
      if choice.id == '' then
        if state.active_run or state.starting then ui.error('Finish or cancel the active run first'); return end
        request('session.open', {}, function(open_error, session)
          if open_error then ui.error(error_text(open_error)); return end
          state.session, state.latest_proposal = session, nil
          ui.reset(session.title)
          ui.message('Session', session.id)
          M.open()
        end)
      else
        M.resume(choice.id)
      end
    end)
  end)
end

function M.resume(id)
  if state.active_run or state.starting then
    ui.error('Finish or cancel the active run before switching sessions')
    return
  end
  request('session.resume', { session_id = id }, function(err, result)
    if err then ui.error(error_text(err)); return end
    state.session, state.latest_proposal = result.session, nil
    ui.reset(result.session.title)
    ui.message('Session', result.session.id)
    if result.events_truncated or result.proposals_truncated then
      ui.message('Recent history', 'This view is bounded. Earlier records remain saved; fetch a proposal by its ID to review its complete content.')
    end
    for _, event in ipairs(result.events) do ui.event(event) end
    for _, proposal in ipairs(result.proposals) do
      state.proposals[proposal.id] = proposal
      if proposal.status == 'pending' or proposal.status == 'proposed' then
        state.latest_proposal = proposal.id
        ui.proposal(proposal)
      elseif proposal.status == 'unknown' or proposal.status == 'applying' then
        ui.message('Unresolved proposal ' .. proposal.id, 'Outcome is unknown. It will not be automatically reapplied.')
      end
    end
    M.open()
  end)
end

local function proposal_id(id)
  if id and id ~= '' then return id end
  return state.latest_proposal
end

function M.review(id)
  id = proposal_id(id)
  if not id then ui.error('No proposal is selected'); return end
  request('proposal.get', { proposal_id = id }, function(err, proposal)
    if err then ui.error(error_text(err)); return end
    state.proposals[id] = proposal
    ui.review(proposal)
  end)
end

function M.apply(id)
  id = proposal_id(id)
  if not id then ui.error('No proposal is selected'); return end
  if state.applying[id] then ui.error('This proposal is already being applied'); return end
  state.applying[id] = true
  request('proposal.prepare', { proposal_id = id }, function(err, proposal)
    if err then state.applying[id] = nil; ui.error(error_text(err)); return end
    state.proposals[id] = proposal
    -- prepare is the authoritative admission for resumed runs; a local fence
    -- remains authoritative even if a delayed prepare response arrives later.
    if not state.runs[proposal.run_id] then
      state.runs[proposal.run_id] = { id = proposal.run_id, generation = proposal.run_generation, status = 'completed' }
    end
    local receipt = buffers.apply(proposal, state.opts.root, function(run_id, generation)
      local run = state.runs[run_id]
      return not state.fences[run_id] and run and run.generation == generation
        and run.status ~= 'cancelled' and run.status ~= 'interrupted' and run.status ~= 'failed'
    end)
    receipt.proposal_id, receipt.apply_token = proposal.id, proposal.apply_token
    -- Use this connection only. Reconnecting must not imply retrying an effect.
    state.client:request('proposal.record', receipt, function(record_error, saved)
      state.applying[id] = nil
      if record_error then
        ui.error('Buffer outcome: ' .. receipt.status .. '. The receipt was not durably acknowledged: '
          .. error_text(record_error) .. '. Reconcile the proposal before retrying.')
        return
      end
      state.proposals[id] = saved
      ui.message('Proposal ' .. saved.status, receipt.detail or id)
    end)
  end)
end

function M.reject(id)
  id = proposal_id(id)
  if not id then ui.error('No proposal is selected'); return end
  request('proposal.reject', { proposal_id = id }, function(err, proposal)
    if err then ui.error(error_text(err)); return end
    state.proposals[id] = proposal
    ui.message('Proposal rejected', id)
  end)
end

function M.search(query)
  if type(query) ~= 'string' or query:match('^%s*$') then
    vim.ui.input({ prompt = 'Search Rigged project memory: ' }, function(value)
      if value and not value:match('^%s*$') then M.search(value) end
    end)
    return
  end
  request('memory.search', { query = query, limit = 20 }, function(err, result)
    if err then ui.error(error_text(err)); return end
    state.last_search = { query = query, event_ids = {} }
    ui.message('Project memory search', query .. '\n' .. #result.events .. ' matching events')
    for _, event in ipairs(result.events) do
      table.insert(state.last_search.event_ids, event.id)
      ui.message('Source', 'Session: ' .. event.session_id .. '\nEvent: ' .. event.id)
      ui.event(event)
    end
    M.open()
  end)
end

cancel_run = function(id)
  state.fences[id] = true -- Fence locally before any asynchronous request.
  if state.cancel_sent[id] then return end
  state.cancel_sent[id] = true
  if not state.client or state.client.closed then
    ui.message('Run fenced', 'The connection is closed; the service outcome requires reconciliation.')
    return
  end
  state.client:request('run.cancel', { run_id = id }, function(err, run)
    if err then ui.error(error_text(err)); return end
    remember_run(run)
    if state.active_run == id then state.active_run = nil end
  end)
end

function M.cancel()
  if state.starting then
    state.starting.cancelled = true
  end
  if state.active_run then
    cancel_run(state.active_run)
  elseif state.starting then
    ui.message('Cancellation requested', 'Pending startup is fenced; no later start response will admit an edit.')
  else
    ui.message('No active run', 'There is no running task to cancel.')
  end
end

function M.stop()
  state.shutting_down = true
  for id, _ in pairs(state.runs) do state.fences[id] = true end
  if state.client then state.client:stop() end
end

-- Read-only diagnostic state for :checkhealth and integration tests.
function M.status()
  return {
    ready = state.ready,
    sidecar_pid = state.client and state.client.process and state.client.process.pid,
    session_id = state.session and state.session.id,
    active_run = state.active_run,
    starting = state.starting ~= nil,
    latest_proposal = state.latest_proposal,
    proposals = vim.deepcopy(state.proposals),
    runs = vim.deepcopy(state.runs),
    root = state.opts and state.opts.root,
    last_search = vim.deepcopy(state.last_search),
  }
end

return M
