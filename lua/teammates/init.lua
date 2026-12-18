local M = {}
local Transport = require('teammates.transport')
local buffers = require('teammates.buffers')
local ui = require('teammates.ui')
local Workspace = require('teammates.workspace')
local Treesitter = require('teammates.treesitter')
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
  if old and (newer(old.generation, run.generation) or (old.generation == run.generation and terminal(old.status) and not terminal(run.status))) then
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
local request

local function notification(event, data)
  if event == 'permission.requested' then
    local client = state.client
    local label = string.format('Teammates · %s (%s) requests %s on %s · %s', data.name, data.agent_id, data.tool, data.target, data.detail)
    vim.ui.select({ 'Deny', 'Allow once' }, { prompt = label:gsub('%c', ' ') }, function(choice)
      if state.client == client and not client.closed then
        client:request('permission.respond', { request_id = data.request_id, decision = choice == 'Allow once' and 'allow_once' or 'deny' }, function(err)
          if err then
            ui.error(err.message)
          end
        end)
      end
    end)
    return
  end
  if event == 'responsibility.progress' then
    if data.status ~= 'running' then
      local file = data.file_id
      for _, entry in pairs(state.workspace and state.workspace.entries or {}) do
        if entry.document_id == file then
          file = entry.path
          break
        end
      end
      local status = type(data.denial) == 'string' and data.denial or data.status
      vim.notify('Teammates · ' .. data.actor_id .. ' · ' .. file .. ' · ' .. status .. '. Open :TeammatesResponsibilities to inspect.')
    end
    return
  end
  if (event == 'workspace.available' or event == 'thread.available') and state.opts.socket then
    state.workspace:available(data)
    return
  end
  if state.workspace then
    state.workspace:on_event(event, data)
  end
  if event == 'run.started' then
    remember_run(data)
    if not state.fences[data.id] then
      state.active_run = data.id
    end
    ui.message('Run started', data.id .. '\n' .. data.agent_id)
    if state.starting and state.starting.cancelled then
      cancel_run(data.id)
    end
  elseif event == 'run.proposal' then
    state.proposals[data.id] = data
    if data.document_id or (state.session and state.session.id == data.session_id) then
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
  elseif event == 'task.updated' then
    state.tasks[data.id] = data
    if state.client and state.client.automation and data.run_id then
      local client = state.client
      client:request('agent.get', { thread_id = data.thread_id, run_id = data.run_id }, function(err, task)
        if client ~= state.client then
          return
        end
        if err then
          ui.error(error_text(err))
          return
        end
        ui.message('Assignment · ' .. data.agent_id .. ' · ' .. task.status, type(task.answer) == 'string' and task.answer or data.id)
        if data.has_draft then
          ui.message('Draft available', 'Use :TeammatesReviewIntegration in the parent file.')
        end
      end)
      return
    end
    ui.message('Task ' .. data.status, data.id .. (type(data.detail) == 'string' and ('\n' .. data.detail) or ''))
  end
end

local function valid_thread_id(id)
  return type(id) == 'string'
    and id ~= '00000000-0000-0000-0000-000000000000'
    and id == id:lower()
    and id:match('^%x%x%x%x%x%x%x%x%-%x%x%x%x%-%x%x%x%x%-%x%x%x%x%-%x%x%x%x%x%x%x%x%x%x%x%x$')
end

function M.setup(opts)
  opts = opts or {}
  if opts.thread_id ~= nil then
    assert(opts.socket and valid_thread_id(opts.thread_id), 'Expected a private socket and a child Thread ID')
  end
  if vim.fn.has('nvim-0.10') ~= 1 then
    error('Teammates requires Neovim 0.10 or newer')
  end
  if state.treesitter then
    state.treesitter:close()
  end
  if state.workspace then
    state.workspace:close()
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
    error('Teammates project root must be an existing directory')
  end
  root = vim.fs.normalize(root)
  local db = opts.db or (vim.fn.stdpath('state') .. '/teammates/' .. vim.fn.sha256(root):sub(1, 24) .. '.sqlite3')
  db = vim.fn.fnamemodify(db, ':p')
  vim.fn.mkdir(vim.fn.fnamemodify(db, ':h'), 'p')
  if opts.server then
    assert(not opts.socket and not opts.cmd, 'Choose one of server, socket or cmd')
    assert(opts.server:match('^https?://'), 'Expected an HTTP(S) server origin')
    opts = vim.tbl_extend('force', opts, { cmd = { opts.binary or 'teammates', 'connect', '--server', opts.server } })
  end
  local semantic_config = opts.treesitter
  if opts.socket or opts.server then
    semantic_config = false
  end
  state.treesitter = Treesitter.new({
    config = semantic_config,
    root = root,
    db = db,
    custom_command = opts.cmd ~= nil,
    message = ui.message,
    request = function(method, params, callback)
      request(method, params, callback)
    end,
  })
  local cmd = opts.cmd or { opts.binary or 'teammates', 'serve', '--db', db, '--root', root }
  if not opts.cmd and state.treesitter.config_path then
    vim.list_extend(cmd, { '--treesitter-config', state.treesitter.config_path })
  end
  state.opts = {
    socket = opts.socket,
    automation_socket = opts.automation_socket,
    thread_id = opts.thread_id,
    server = opts.server,
    root = root,
    db = db,
    cmd = cmd,
    agent_id = opts.agent_id,
  }
  state.client, state.session, state.active_run, state.starting = nil, nil, nil, nil
  state.ready, state.connecting = false, false
  state.shutting_down = false
  state.waiters, state.runs, state.fences, state.cancel_sent = {}, {}, {}, {}
  state.proposals, state.applying, state.latest_proposal = {}, {}, nil
  state.commit_ids, state.last_assignment = {}, nil
  state.tasks = {}
  state.last_grant = nil
  local endpoint_dir = opts.socket and (db .. '.pending/' .. vim.fn.sha256(opts.socket):sub(1, 16))
  state.workspace = Workspace.new({
    root = root,
    outbox_dir = opts.outbox_dir or endpoint_dir or (db .. '.pending'),
    request = function(method, params, callback)
      request(method, params, callback)
    end,
    message = ui.message,
    error = ui.error,
    open = function()
      M.open()
    end,
    review_text = ui.review_text,
    semantic = state.treesitter,
  })
  if opts.socket then
    require('teammates.shared').install(state.workspace, opts, db)
    local ws = state.workspace
    vim.schedule(function()
      if not ws.closed then
        M.request('workspace.subscribe', {}, function() end)
      end
    end)
  end
  local group = vim.api.nvim_create_augroup('TeammatesLifecycle', { clear = true })
  vim.api.nvim_create_autocmd('FileType', {
    group = group,
    callback = function(args)
      if state.ready and vim.bo[args.buf].buftype == '' and vim.api.nvim_buf_get_name(args.buf) ~= '' then
        state.treesitter:filetype_changed(args.buf)
        state.treesitter:bind_all(function()
          if state.workspace then
            state.workspace:on_event('workspace.changed')
          end
        end)
      end
    end,
  })
  vim.api.nvim_create_autocmd('VimLeavePre', {
    group = group,
    callback = function()
      state.shutting_down = true
      if state.treesitter then
        state.treesitter:close()
      end
      if state.workspace then
        state.workspace:close()
      end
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
  local signing_in = state.opts.server and (vim.env.TEAMMATES_TOKEN or '') == ''
  client = Transport.new({
    cmd = state.opts.cmd,
    socket = state.opts.socket,
    thread_id = state.opts.thread_id,
    on_event = function(event, data)
      if state.client ~= client then
        return
      end
      if signing_in and event == 'auth.github' and state.connecting then
        signing_in = false
        local code = data.user_code
        if type(code) ~= 'string' or not code:match('^%w%w%w%w%-%w%w%w%w$') then
          client:stop()
          return
        end
        vim.ui.select({ 'Open GitHub', 'Cancel' }, {
          prompt = 'Sign in to ' .. state.opts.server .. ' with code ' .. code .. '. Verify the app and permissions.',
        }, function(choice)
          if state.client ~= client or client.closed then
            return
          end
          if choice ~= 'Open GitHub' then
            client:stop()
            return
          end
          vim.notify('Enter ' .. code .. ' at https://github.com/login/device')
          vim.ui.open('https://github.com/login/device')
        end)
      elseif state.opts.server and event == 'auth.error' then
        ui.error('GitHub sign-in failed. Check the server URL, OAuth setup and device code, then retry.')
      elseif not state.opts.server then
        notification(event, data)
      end
    end,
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
      if state.workspace then
        state.workspace:disconnected(message)
      end
      if not state.shutting_down and state.opts.socket then
        local opts = state.opts
        opts.delay = math.min((opts.delay or 125) * 2, 10000)
        vim.defer_fn(function()
          if state.opts == opts and not state.shutting_down and not state.ready then
            service(function() end)
          end
        end, opts.delay)
      elseif not state.shutting_down then
        ui.message('Sidecar connection closed', message .. '\nSaved sessions can be reopened with :TeammatesSessions.')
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
  local identity = state.opts.socket and state.workspace.shared.client or (state.opts.server and Workspace.operation_id())
  client:request('hello', identity and { client_instance_id = identity } or {}, function(err, hello)
    if err then
      finish_connect(err)
      return
    end
    if
      hello.protocol_version ~= 1
      or (state.opts.socket and (not hello.workspace_id or not hello.stream_id))
      or (state.opts.server and not vim.tbl_contains(hello.capabilities or {}, 'shared_discussions'))
      or (not state.opts.server and not state.opts.socket and vim.fs.normalize(hello.root) ~= state.opts.root)
    then
      finish_connect({ code = 'wrong_service', message = 'Sidecar protocol or project root does not match this editor' })
      client:stop()
      return
    end
    local function ready(jobs)
      if state.client ~= client or client.closed then
        return
      end
      hello.acp = jobs.acp
      if state.opts.socket and not state.workspace:enroll(hello) then
        finish_connect({ code = 'wrong_service', message = 'Workspace enrollment failed' })
        client:stop()
        return
      end
      client.agent_tasks = vim.tbl_contains(jobs.capabilities or {}, 'agent_tasks')
      state.selection_runs = client.agent_tasks and vim.tbl_contains(jobs.capabilities or {}, 'run_selection_context')
      state.username = hello.username
      state.agents = hello.acp and hello.acp.agents or {}
      state.default_agent = hello.acp and type(hello.acp.default) == 'string' and hello.acp.default or nil
      state.ready = true
      state.opts.delay = nil
      if state.opts.socket then
        state.workspace:connected(client)
      end
      state.treesitter:connected()
      finish_connect(nil)
      state.treesitter:bind_all()
    end
    if not state.opts.automation_socket or not state.opts.socket or state.opts.thread_id then
      ready(state.opts.socket and {} or hello)
      return
    end
    local automation
    automation = Transport.new({
      socket = state.opts.automation_socket,
      on_event = client.on_event,
      on_error = client.on_error,
      on_exit = function()
        if client.automation == automation and not client.closed then
          client.automation = nil
          client.agent_tasks = false
          state.selection_runs = false
          state.agents = {}
          ui.error('Automation disconnected. Reconnect to resume agent work.')
        end
      end,
    })
    if not automation:start() then
      ready({})
      return
    end
    automation:request('hello', { client_instance_id = identity, workspace_id = hello.workspace_id, stream_id = hello.stream_id }, function(failure, jobs)
      if client.closed or state.client ~= client then
        automation:stop()
        return
      end
      if
        failure
        or not vim.tbl_contains(jobs.capabilities or {}, 'acp_automation')
        or jobs.workspace_id ~= hello.workspace_id
        or jobs.stream_id ~= hello.stream_id
        or jobs.primary_thread_id ~= hello.primary_thread_id
      then
        automation:stop()
        ui.error(failure and failure.message or 'Wrong automation workspace')
        ready({})
        return
      end
      client.automation = automation
      client.automation_thread = jobs.primary_thread_id
      ready(jobs)
    end)
  end)
end

request = function(method, params, callback)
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

local function start_prompt(prompt, capture, selection)
  if type(prompt) ~= 'string' or prompt:match('^%s*$') then
    vim.ui.input({ prompt = 'Teammates prompt: ' }, function(value)
      if value and not value:match('^%s*$') then
        start_prompt(value, capture, selection)
      end
    end)
    return
  end
  if state.starting or state.active_run then
    ui.error('A run is active; cancel it or wait before starting another')
    return
  end
  local start = { cancelled = false }
  state.starting = start
  ui.open()
  ui.message(ui.author('User', state.username), prompt)
  local function fail(err)
    if state.starting == start then
      state.starting = nil
    end
    ui.error(error_text(err))
  end
  if state.client and state.client.automation then
    local client = state.client
    if not selection then
      fail('Wait for the synchronized selection before asking a teammate')
      return
    end
    local params = {
      op_id = Workspace.operation_id(),
      thread_id = client.automation_thread,
      agent_id = state.opts.agent_id or state.default_agent,
      selection = selection,
      prompt = prompt,
    }
    client:request('agent.start', params, function(err, run)
      if err then
        fail(err)
        return
      end
      if state.client ~= client then
        return
      end
      state.starting = nil
      run.id = run.run_id
      remember_run(run)
      state.active_run = run.id
      if start.cancelled then
        cancel_run(run.id)
        return
      end
      local function poll()
        if state.client ~= client or client.closed or state.fences[run.id] then
          return
        end
        client:request('agent.get', { thread_id = run.thread_id, run_id = run.id }, function(failure, result)
          if state.client ~= client or state.fences[run.id] then
            return
          end
          if failure then
            state.active_run = nil
            fail(failure)
            return
          end
          result.id = run.id
          remember_run(result)
          if result.status == 'running' then
            vim.defer_fn(poll, 500)
          else
            ui.message('Teammates · ' .. result.status, result.answer or run.id)
            if result.draft then
              ui.message('Draft available', 'Review the child Thread before integration.')
            end
          end
        end)
      end
      poll()
    end)
    return
  end
  if state.opts.socket then
    fail('Configure automation_socket for this worktree to ask an agent')
    return
  end
  local function capture_begin(session)
    if start.cancelled then
      if state.starting == start then
        state.starting = nil
      end
      return
    end
    capture.session_id = session.id
    request('buffer.capture', capture, function(err, snapshot)
      if err then
        fail(err)
        return
      end
      if start.cancelled then
        if state.starting == start then
          state.starting = nil
        end
        return
      end
      if selection and not state.selection_runs then
        fail('The owner does not support selection runs')
        return
      end
      local params = {
        session_id = session.id,
        snapshot_id = snapshot.id,
        prompt = prompt,
        selection = selection,
        agent_id = state.opts.agent_id,
      }
      request('run.start', params, function(run_error, run)
        if run_error then
          fail(run_error)
          return
        end
        remember_run(run)
        if state.starting == start then
          state.starting = nil
        end
        if start.cancelled then
          cancel_run(run.id)
        elseif not terminal(state.runs[run.id].status) and not state.fences[run.id] then
          state.active_run = run.id
        end
      end)
    end)
  end
  local function begin(session)
    state.treesitter:bind_all(function()
      capture_begin(session)
    end)
  end
  if state.session then
    begin(state.session)
  else
    request('session.open', { title = prompt:sub(1, 80) }, function(err, session)
      if err then
        fail(err)
        return
      end
      state.session = session
      ui.message('Session', session.id)
      begin(session)
    end)
  end
end

local function with_selection(buf, range, callback)
  local workspace = state.workspace
  local text = require('teammates.text').from_buffer(buf)
  local first, last = Workspace.selected_range(buf, range)
  local entry = workspace.entries[buf]
  local frozen = state.opts.socket and entry and workspace:freeze(buf, range)
  if state.opts.socket and entry and not frozen then
    return
  end
  local observed = entry and entry.ack and entry.ack.text == text and entry.ack.version
  workspace:flush(buf, function(err, current)
    if err then
      ui.error(error_text(err))
      return
    end
    if workspace ~= state.workspace or (entry and entry ~= current) then
      ui.error('Attachment changed')
      return
    end
    local receipt = frozen and frozen.dependency and workspace.shared.receipts[frozen.dependency]
    local version = receipt and (receipt.authored_version or receipt.version) or (frozen and frozen.version) or observed
    if not version and current.ack.text == text then
      version = current.ack.version
    end
    if not version then
      ui.error('Selection changed before synchronization. Select again.')
      return
    end
    callback({ document_id = current.document_id, version = version, start = first, ['end'] = last }, text)
  end)
end

function M.ask(prompt, range)
  ensure_setup()
  local buf = source_buffer()
  if not buf then
    ui.error('Select a named file buffer before asking Teammates')
    return
  end
  local capture, err = buffers.capture(buf, state.opts.root)
  if not capture then
    ui.error(error_text(err))
    return
  end
  if range or state.opts.automation_socket then
    range = range or { line1 = 1, line2 = vim.api.nvim_buf_line_count(buf) }
    with_selection(buf, range, function(selection)
      start_prompt(prompt, capture, selection)
    end)
  else
    start_prompt(prompt, capture)
  end
end

function M.context(range, callback)
  ensure_setup()
  local buf = source_buffer()
  if not buf then
    ui.error('Select a named file buffer for context')
    return
  end
  with_selection(buf, range, function(selection, text)
    request('context.selection', selection, function(err, page)
      if err then
        ui.error(error_text(err))
        return
      end
      if page.root.document_hash ~= vim.fn.sha256(text) or page.root.text ~= text:sub(selection.start + 1, selection['end']) then
        ui.error('Selection differs from the registered version')
        return
      end
      if callback then
        callback(page)
        return
      end
      ui.open()
      ui.message('Selection context', vim.inspect(page))
    end)
  end)
end

function M.shared()
  ensure_setup()
  if not state.opts.server then
    ui.error('Configure server in Teammates setup')
    return
  end
  request('shared.list', {}, function(err, list)
    if err then
      ui.error(error_text(err))
      return
    end
    if #list.items == 0 then
      vim.notify('Signed in as ' .. (state.username or 'member') .. '. Ask the owner to grant access, then run :TeammatesShared again.')
      return
    end
    vim.ui.select(list.items, {
      prompt = 'Shared discussions',
      format_item = function(item)
        return item.kind .. ' · ' .. item.title .. ' [' .. item.id .. ']'
      end,
    }, function(choice)
      if not choice then
        return
      end
      ui.open()
      ui.reset(choice.title)
      local function read(after)
        request('shared.read', { kind = choice.kind, id = choice.id, after = after }, function(failure, page)
          if failure then
            ui.error(error_text(failure))
            return
          end
          ui.append(page.text, page.author_lines)
          if not page.done then
            read(page.next)
          elseif choice.reply then
            vim.ui.input({ prompt = 'Reply (Esc to skip): ' }, function(body)
              if body and not body:match('^%s*$') then
                request('shared.reply', { id = choice.id, body = body, op_id = Workspace.operation_id() }, function(problem)
                  if problem then
                    ui.error(error_text(problem))
                  else
                    ui.message(ui.author('You', state.username), body)
                  end
                end)
              end
            end)
          end
        end)
      end
      read('0')
    end)
  end)
end

function M.sessions()
  ensure_setup()
  if state.opts.server then
    return M.shared()
  end
  request('session.list', {}, function(err, result)
    if err then
      ui.error(error_text(err))
      return
    end
    local choices = { { id = '', title = 'Create a new session' } }
    for _, session in ipairs(result.sessions) do
      table.insert(choices, session)
    end
    vim.ui.select(choices, {
      prompt = 'Teammates sessions',
      format_item = function(item)
        return item.title .. (item.id ~= '' and ('  [' .. item.id .. ']') or '')
      end,
    }, function(choice)
      if not choice then
        return
      end
      if choice.id == '' then
        if state.active_run or state.starting then
          ui.error('Finish or cancel the active run first')
          return
        end
        request('session.open', {}, function(open_error, session)
          if open_error then
            ui.error(error_text(open_error))
            return
          end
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
    if err then
      ui.error(error_text(err))
      return
    end
    state.session, state.latest_proposal = result.session, nil
    ui.reset(result.session.title)
    ui.message('Session', result.session.id)
    if result.events_truncated or result.proposals_truncated then
      ui.message('Recent history', 'This view is bounded. Earlier records remain saved; fetch a proposal by its ID to review its complete content.')
    end
    for _, event in ipairs(result.events) do
      ui.event(event)
    end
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
  if id and id ~= '' then
    return id
  end
  return state.latest_proposal
end

function M.review(id)
  id = proposal_id(id)
  if not id then
    ui.error('No proposal is selected')
    return
  end
  request('proposal.get', { proposal_id = id }, function(err, proposal)
    if err then
      ui.error(error_text(err))
      return
    end
    state.proposals[id] = proposal
    ui.review(proposal)
  end)
end

function M.apply(id)
  id = proposal_id(id)
  if not id then
    ui.error('No proposal is selected')
    return
  end
  if state.applying[id] then
    ui.error('This proposal is already being applied')
    return
  end
  local known = state.proposals[id]
  if not known then
    request('proposal.get', { proposal_id = id }, function(err, proposal)
      if err then
        ui.error(error_text(err))
        return
      end
      state.proposals[id] = proposal
      M.apply(id)
    end)
    return
  end
  if known.document_id then
    if state.fences[known.run_id] then
      ui.error('This run is locally fenced; its proposal cannot be applied')
      return
    end
    state.applying[id] = true
    state.commit_ids[id] = state.commit_ids[id] or Workspace.operation_id()
    request(
      'proposal.commit',
      { proposal_id = id, document_id = known.document_id, expected_version = known.base_version, op_id = state.commit_ids[id] },
      function(err, result)
        state.applying[id] = nil
        if err then
          ui.error(error_text(err))
          return
        end
        state.proposals[id] = result.proposal
        ui.message('Shared proposal applied', id .. '\nThe canonical document was updated; attached buffers will reconcile the result.')
        state.workspace:on_event('workspace.changed')
      end
    )
    return
  end
  state.applying[id] = true
  request('proposal.prepare', { proposal_id = id }, function(err, proposal)
    if err then
      state.applying[id] = nil
      ui.error(error_text(err))
      return
    end
    state.proposals[id] = proposal
    -- prepare is the authoritative admission for resumed runs; a local fence
    -- remains authoritative even if a delayed prepare response arrives later.
    if not state.runs[proposal.run_id] then
      state.runs[proposal.run_id] = { id = proposal.run_id, generation = proposal.run_generation, status = 'completed' }
    end
    local receipt = buffers.apply(proposal, state.opts.root, function(run_id, generation)
      local run = state.runs[run_id]
      return not state.fences[run_id]
        and run
        and run.generation == generation
        and run.status ~= 'cancelled'
        and run.status ~= 'interrupted'
        and run.status ~= 'failed'
    end)
    receipt.proposal_id, receipt.apply_token = proposal.id, proposal.apply_token
    -- Use this connection only. Reconnecting must not imply retrying an effect.
    state.client:request('proposal.record', receipt, function(record_error, saved)
      state.applying[id] = nil
      if record_error then
        ui.error(
          'Buffer outcome: '
            .. receipt.status
            .. '. The receipt was not durably acknowledged: '
            .. error_text(record_error)
            .. '. Reconcile the proposal before retrying.'
        )
        return
      end
      state.proposals[id] = saved
      ui.message('Proposal ' .. saved.status, receipt.detail or id)
    end)
  end)
end

function M.reject(id)
  id = proposal_id(id)
  if not id then
    ui.error('No proposal is selected')
    return
  end
  request('proposal.reject', { proposal_id = id }, function(err, proposal)
    if err then
      ui.error(error_text(err))
      return
    end
    state.proposals[id] = proposal
    ui.message('Proposal rejected', id)
  end)
end

function M.search(query)
  if type(query) ~= 'string' or query:match('^%s*$') then
    vim.ui.input({ prompt = 'Search Teammates project memory: ' }, function(value)
      if value and not value:match('^%s*$') then
        M.search(value)
      end
    end)
    return
  end
  request('memory.search', { query = query, limit = 20 }, function(err, result)
    if err then
      ui.error(error_text(err))
      return
    end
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

function M.attach()
  ensure_setup()
  local buf = source_buffer()
  if not buf then
    ui.error('Select a named file buffer before attaching')
    return
  end
  state.workspace:attach(buf)
end

function M.comment(body, range)
  ensure_setup()
  local buf = source_buffer()
  if not buf then
    ui.error('Select a named file buffer before commenting')
    return
  end
  if state.opts.socket then
    local workspace = state.workspace
    local capture = workspace:freeze(buf, range)
    if not capture then
      return
    end
    local function submit(value)
      if value and not value:match('^%s*$') then
        workspace:post(capture, value)
      end
    end
    if not body or body:match('^%s*$') then
      vim.ui.input({ prompt = 'Comment: ' }, submit)
    else
      submit(body)
    end
    return
  end
  local workspace = state.workspace
  local start, finish = Workspace.selected_range(buf, range)
  local frozen = require('teammates.text').from_buffer(buf)
  local function submit(body)
    if workspace.closed or not vim.api.nvim_buf_is_loaded(buf) or require('teammates.text').from_buffer(buf) ~= frozen then
      ui.error('Source changed while composing. Select again or use shared endpoint mode.')
      return
    end
    workspace:comment(buf, body, { start = start, ['end'] = finish }, function(err, annotation)
      if err then
        ui.error(error_text(err))
        return
      end
      ui.message('Comment created', annotation.annotation_id)
      local agents = {}
      for position, agent in body:gmatch('()@([%w_%-]+)') do
        if position == 1 or not body:sub(position - 1, position - 1):match('[%w_@]') then
          if vim.tbl_contains(state.agents, agent) then
            agents[agent] = true
          end
        end
      end
      for agent in pairs(agents) do
        M.assign(annotation.annotation_id, { agent_id = agent })
      end
    end)
  end
  if type(body) ~= 'string' or body:match('^%s*$') then
    vim.ui.input({ prompt = 'Comment (use @agent-id to assign): ' }, function(value)
      if value and not value:match('^%s*$') then
        submit(value)
      end
    end)
  else
    submit(body)
  end
end

function M.responsibilities()
  ensure_setup()
  require('teammates.review').open(state, source_buffer(), nil, true)
end

function M.agent_review(prompt)
  ensure_setup()
  require('teammates.review').open(state, source_buffer(), prompt)
end

function M.review_integration()
  ensure_setup()
  require('teammates.review').open(state, source_buffer())
end

function M.thread_history()
  ensure_setup()
  if state.opts.server then
    ui.error('Thread history requires an owner connection')
    return
  end
  source_buffer()
  service(function(err, client)
    if err then
      ui.error(error_text(err))
      return
    end
    local function read(method, params, show)
      if client ~= state.client then
        return
      end
      client:request(method, params, function(failure, result)
        if failure then
          ui.error(error_text(failure))
        elseif client == state.client then
          show(result)
        end
      end)
    end
    local function inspect(id)
      read('thread.read', { thread_id = id }, function(head)
        read('thread.ancestry', { thread_id = id }, function(ancestry)
          head.after = math.max(0, head.through - 64)
          read('thread.history', head, function(history)
            ui.thread_history(head, ancestry, history)
          end)
        end)
      end)
    end
    local function choose(cursor)
      read('thread.list', cursor, function(page)
        if not page.done then
          table.insert(page.items, {})
        end
        vim.ui.select(page.items, {
          prompt = 'Thread history',
          format_item = function(item)
            if not item.thread_id then
              return 'Older threads…'
            end
            return item.kind .. ' · ' .. os.date('%Y-%m-%d %H:%M', math.floor(item.updated_at / 1000)) .. ' · ' .. item.thread_id
          end,
        }, function(choice)
          if choice and choice.thread_id then
            inspect(choice.thread_id)
          elseif choice then
            choose({ revision = page.revision, offset = page.next })
          end
        end)
      end)
    end
    if state.opts.thread_id then
      inspect(state.opts.thread_id)
    else
      choose({})
    end
  end)
end

function M.fork_thread()
  ensure_setup()
  if not state.opts.socket or not state.ready or #state.workspace.shared.queue > 0 then
    ui.error('Connect to a private owner and synchronize pending edits before forking')
    return
  end
  local client = state.client
  client:request('thread.read', {}, function(err, head)
    if err then
      ui.error(error_text(err))
      return
    end
    client:request('thread.fork', { op_id = Workspace.operation_id(), version = head.version }, function(failure, child)
      if failure then
        ui.error(error_text(failure))
        return
      end
      ui.message('Forked the last synchronized version', 'Child Thread ' .. child.thread_id)
    end)
  end)
end

function M.threads()
  ensure_setup()
  if state.opts.server then
    return M.shared()
  end
  local buf = source_buffer()
  if not buf then
    ui.error('Select a named file buffer to list its threads')
    return
  end
  state.workspace:threads(buf)
end

function M.semantic_status()
  request('semantic.status', {}, function(err, result)
    if err then
      ui.error(error_text(err))
      return
    end
    ui.message('Tree-sitter indexing', vim.inspect(result))
    ui.message('Editor document bindings', vim.inspect(state.treesitter:status().bindings))
    for _, diagnostic in ipairs(state.treesitter.diagnostics) do
      ui.message('Query discovery', diagnostic)
    end
    M.open()
  end)
end

function M.reply(args)
  ensure_setup()
  local id, body = (args or ''):match('^(%S+)%s*(.*)$')
  id = id or state.workspace.last_annotation
  if not id then
    ui.error('Use :TeammatesReply <annotation_id> <message>')
    return
  end
  if not body or body == '' then
    vim.ui.input({ prompt = 'Reply: ' }, function(value)
      if value and not value:match('^%s*$') then
        state.workspace:reply(id, value)
      end
    end)
  else
    state.workspace:reply(id, body)
  end
end

function M.reopen(id)
  ensure_setup()
  state.workspace:resolve(id ~= '' and id or state.workspace.last_annotation, 'open')
end

function M.resolve(id)
  ensure_setup()
  id = id and id ~= '' and id or state.workspace.last_annotation
  if not id then
    ui.error('Use :TeammatesResolve <annotation_id>')
    return
  end
  state.workspace:resolve(id)
end

function M.agent(id)
  ensure_setup()
  request('agent.list', {}, function(err, result)
    if err then
      ui.error(error_text(err))
      return
    end
    local function select_agent(agent)
      if not agent then
        return
      end
      if not vim.tbl_contains(result.agents, agent) then
        ui.error('Unknown ACP agent: ' .. agent)
        return
      end
      state.opts.agent_id = agent
      vim.notify('Teammates ACP agent: ' .. agent)
    end
    if id and id ~= '' then
      select_agent(id)
    elseif #result.agents == 0 then
      ui.error('Configure ACP agents on the owner')
    else
      vim.ui.select(result.agents, {
        prompt = 'Choose an ACP agent',
        format_item = function(agent)
          local actor = result.actors and result.actors[agent]
          return actor and actor.name .. ' · ' .. agent or agent
        end,
      }, select_agent)
    end
  end)
end

function M.assign(id, opts, bound)
  ensure_setup()
  opts = opts or {}
  if not bound then
    state.treesitter:bind_all(function()
      M.assign(id, opts, true)
    end)
    return
  end
  local agent = opts.agent_id or state.opts.agent_id or state.default_agent
  if not agent then
    ui.error('Use :TeammatesAgent to select an ACP agent')
    return
  end
  if not id or id == '' then
    id = state.workspace.last_annotation
  end
  if not id then
    ui.error('Select an annotation ID to assign')
    return
  end
  local function assign(grant_id)
    local params = {
      op_id = Workspace.operation_id(),
      annotation_id = id,
      agent_id = agent,
      mode = opts.mode or 'review',
      grant_id = grant_id,
    }
    local send = state.opts.socket and function(_, p, cb)
      state.workspace:queue('annotation.assign', p, nil, cb)
    end or request
    send('annotation.assign', params, function(err, task)
      if err then
        ui.error(error_text(err))
        return
      end
      state.last_assignment = task
      ui.message('Annotation assigned', id .. '\nTask: ' .. task.id .. '\nMode: ' .. (task.mode or params.mode))
    end)
  end
  if opts.mode == 'direct' and state.client and state.client.automation then
    ui.error('ACP assignments require review. Use :TeammatesAssign and :TeammatesReviewIntegration.')
    return
  end
  if opts.mode == 'direct' then
    request('annotation.read', { annotation_id = id }, function(err, annotation)
      if err then
        ui.error(error_text(err))
        return
      end
      local targets = Workspace.resolution(annotation).targets or {}
      if #targets ~= 1 then
        ui.error('Direct assignment requires one resolved annotation target')
        return
      end
      request('permission.grant', { op_id = Workspace.operation_id(), document_id = targets[1].document_id, agent_id = agent }, function(grant_error, grant)
        if grant_error then
          ui.error(error_text(grant_error))
          return
        end
        state.last_grant = grant.grant_id or grant.id
        if type(state.last_grant) ~= 'string' then
          ui.error('The service returned an invalid permission grant')
          return
        end
        ui.message('Direct edit permission granted', state.last_grant .. '\nRevoke with :TeammatesRevoke ' .. state.last_grant)
        assign(state.last_grant)
      end)
    end)
  else
    assign()
  end
end

function M.revoke(id)
  ensure_setup()
  local recent = state.last_assignment and state.last_assignment.grant_id
  id = id and id ~= '' and id or (type(recent) == 'string' and recent) or state.last_grant
  if not id then
    ui.error('Use :TeammatesRevoke <grant_id>')
    return
  end
  request('permission.revoke', { grant_id = id }, function(err)
    if err then
      ui.error(error_text(err))
      return
    end
    ui.message('Direct edit permission revoked', id)
    if state.last_grant == id then
      state.last_grant = nil
    end
  end)
end

function M.rebind(id, range)
  ensure_setup()
  local buf = source_buffer()
  if not buf then
    ui.error('Select the new annotation target in a source buffer')
    return
  end
  if not id or id == '' then
    id = state.workspace.last_annotation
  end
  if not id then
    ui.error('Use :TeammatesRebind <annotation_id> on the intended range')
    return
  end
  state.workspace:rebind(buf, id, range)
end

function M.undo()
  ensure_setup()
  local buf = source_buffer()
  if buf then
    state.workspace:undo(buf, false)
  else
    ui.error('Select an attached source buffer')
  end
end

function M.redo()
  ensure_setup()
  local buf = source_buffer()
  if buf then
    state.workspace:undo(buf, true)
  else
    ui.error('Select an attached source buffer')
  end
end

local function packet_file(path, export)
  ensure_setup()
  if not path or path == '' then
    vim.ui.input({ prompt = export and 'New export file: ' or 'Workspace packet to import: ', completion = 'file' }, function(value)
      if value and value ~= '' then
        packet_file(value, export)
      end
    end)
    return
  end
  path = vim.fn.fnamemodify(path, ':p')
  if export then
    state.workspace:export(path)
  else
    state.workspace:import(path)
  end
end

function M.sync_export(path)
  packet_file(path, true)
end
function M.sync_import(path)
  packet_file(path, false)
end

function M.recover()
  ensure_setup()
  state.workspace:recover(source_buffer())
end

function M.reconcile()
  ensure_setup()
  state.workspace:reconcile(source_buffer())
end

-- Public asynchronous extension hook. It keeps framing and reconnect behavior
-- identical for the UI and clients using the shared-document API from Lua.
function M.request(method, params, callback)
  request(method, params or {}, callback or function(err)
    if err then
      ui.error(error_text(err))
    end
  end)
end

function M.flush(callback, buf)
  ensure_setup()
  buf = buf or source_buffer()
  if not buf then
    callback({ code = 'invalid_buffer', message = 'Select a named source buffer' })
    return
  end
  state.workspace:flush(buf, callback)
end

cancel_run = function(id)
  state.fences[id] = true -- Fence locally before any asynchronous request.
  if state.cancel_sent[id] then
    return
  end
  state.cancel_sent[id] = true
  if not state.client or state.client.closed then
    ui.message('Run fenced', 'The connection is closed; the service outcome requires reconciliation.')
    return
  end
  local method, params = 'run.cancel', { run_id = id }
  if state.client.automation then
    local current = state.runs[id]
    if not current then
      ui.error('Unknown task')
      return
    end
    method = 'agent.cancel'
    params.thread_id = current.thread_id
    params.generation = current.generation
    params.op_id = Workspace.operation_id()
  end
  state.client:request(method, params, function(err, run)
    if run then
      run.id = id
    end
    if err then
      ui.error(error_text(err))
      return
    end
    remember_run(run)
    if state.active_run == id then
      state.active_run = nil
    end
  end)
end

function M.cancel(id)
  if id and id ~= '' then
    cancel_run(id)
    return
  end
  if state.starting then
    state.starting.cancelled = true
  end
  local running = {}
  for run_id, run in pairs(state.runs) do
    if not terminal(run.status) and not state.fences[run_id] then
      running[#running + 1] = run_id
    end
  end
  if #running > 1 then
    vim.ui.select(running, { prompt = 'Run to cancel' }, function(choice)
      if choice then
        cancel_run(choice)
      end
    end)
  elseif #running == 1 then
    cancel_run(running[1])
  elseif state.starting then
    ui.message('Cancellation requested', 'Pending startup is fenced; no later start response will admit an edit.')
  else
    ui.message('No active run', 'There is no running task to cancel.')
  end
end

function M.stop()
  state.shutting_down = true
  if state.treesitter then
    state.treesitter:close()
  end
  if state.workspace then
    state.workspace:close()
  end
  for id, _ in pairs(state.runs) do
    state.fences[id] = true
  end
  if state.client then
    state.client:stop()
  end
end

-- Read-only diagnostic state for :checkhealth and integration tests.
function M.status()
  return {
    ready = state.ready,
    thread_id = state.opts and state.opts.thread_id,
    username = state.ready and state.username or nil,
    sidecar_pid = state.client and state.client.process and state.client.process.pid,
    session_id = state.session and state.session.id,
    active_run = state.active_run,
    starting = state.starting ~= nil,
    latest_proposal = state.latest_proposal,
    proposals = vim.deepcopy(state.proposals),
    runs = vim.deepcopy(state.runs),
    root = state.opts and state.opts.root,
    last_search = vim.deepcopy(state.last_search),
    workspace = state.workspace and state.workspace:status(),
    last_assignment = vim.deepcopy(state.last_assignment),
    tasks = vim.deepcopy(state.tasks or {}),
    last_grant = state.last_grant,
    treesitter = state.treesitter and state.treesitter:status(),
  }
end

return M
