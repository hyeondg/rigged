vim.env.TEAMMATES_ACP_CONFIG = vim.fn.getcwd() .. '/tests/agents.json'
-- nvim --headless -u NONE -l tests/neovim_workspace.lua
-- Set TEAMMATES_BIN to additionally exercise the real Rust workspace service.
vim.opt.runtimepath:prepend(vim.fn.getcwd())
vim.cmd('runtime plugin/teammates.lua')
local Workspace = require('teammates.workspace')
local Transport = require('teammates.transport')
local text = require('teammates.text')
local uv = vim.uv or vim.loop
local fixture = vim.fn.tempname()
vim.fn.mkdir(fixture, 'p')
local root = uv.fs_realpath(fixture)
local checks, files = 0, 0
local workspaces = {}
local peers = {}

local function check(value, message)
  assert(value, message)
  checks = checks + 1
end

local function same(actual, expected, message)
  check(vim.deep_equal(actual, expected), message .. '\nactual: ' .. vim.inspect(actual) .. '\nexpected: ' .. vim.inspect(expected))
end

local function await(predicate, message)
  check(vim.wait(10000, predicate, 5), message)
end

local function source(body)
  files = files + 1
  local path = root .. '/source-' .. files .. '.rs'
  vim.fn.writefile(vim.split(body, '\n', { plain = true }), path, 'b')
  vim.cmd('edit! ' .. vim.fn.fnameescape(path))
  return vim.api.nvim_get_current_buf(), path
end

local function fake()
  local server = { version = 0, documents = {}, annotations = {}, requests = {}, outcomes = {}, held = {}, hold_edit = false }
  local ws
  local function snapshot(doc, created)
    return {
      document_id = doc.id,
      path = doc.path,
      text = doc.text,
      version = tostring(server.version),
      content_hash = vim.fn.sha256(doc.text),
      byte_length = #doc.text,
      created = created or false,
    }
  end
  local function perform(method, p, callback)
    local outcome = p.op_id and server.outcomes[p.op_id]
    if outcome then
      callback(nil, vim.deepcopy(outcome))
      return
    end
    local result, err
    if method == 'document.open' then
      local doc = server.documents[p.path]
      local created = not doc
      if created then
        server.version = server.version + 1
        doc = { id = 'document-' .. server.version, path = p.path, text = p.text }
        server.documents[p.path], server.documents[doc.id] = doc, doc
      end
      result = snapshot(doc, created)
    elseif method == 'document.read' then
      result = snapshot(assert(server.documents[p.document_id]))
    elseif method == 'document.edit' then
      local doc = assert(server.documents[p.document_id])
      if p.base_version ~= tostring(server.version) then
        err = { code = 'stale_version', message = 'The shared document changed' }
      else
        doc.text = text.apply(doc.text, p.edits)
        server.version = server.version + 1
        result = snapshot(doc)
      end
    elseif method == 'annotation.list' then
      local annotations = {}
      for _, annotation in pairs(server.annotations) do
        if annotation.original.document_id == p.document_id then
          annotations[#annotations + 1] = vim.deepcopy(annotation)
        end
      end
      result = { annotations = annotations, version = tostring(server.version) }
    elseif method == 'annotation.create' then
      server.version = server.version + 1
      local doc = server.documents[p.document_id]
      local target = { document_id = doc.id, path = doc.path, start = p.start, ['end'] = p['end'], quote = doc.text:sub(p.start + 1, p['end']) }
      result = {
        annotation_id = 'annotation-' .. server.version,
        body = p.body,
        author = p.author,
        status = 'open',
        original = vim.deepcopy(target),
        replies = {},
        resolution = { status = 'attached', targets = { target } },
      }
      server.annotations[result.annotation_id] = result
    elseif method == 'annotation.reply' then
      server.version = server.version + 1
      result = server.annotations[p.annotation_id]
      result.replies[#result.replies + 1] = { body = p.body, author = p.author }
    elseif method == 'annotation.set_status' then
      server.version = server.version + 1
      result = server.annotations[p.annotation_id]
      result.status = p.status
    else
      error('Unexpected fake method: ' .. method)
    end
    if result and p.op_id then
      server.outcomes[p.op_id] = vim.deepcopy(result)
    end
    if method == 'document.edit' and server.lose_reply and not err then
      server.lose_reply = false
      callback({ code = 'transport_closed', message = 'Lost receipt after durable commit' })
    else
      callback(err, result and vim.deepcopy(result))
    end
  end
  ws = Workspace.new({
    root = root,
    outbox_dir = root .. '/pending-' .. tostring(#workspaces + 1),
    request = function(method, params, callback)
      server.requests[#server.requests + 1] = { method = method, params = vim.deepcopy(params) }
      if method == 'document.edit' and server.hold_edit then
        server.held[#server.held + 1] = function()
          perform(method, params, callback)
        end
      else
        vim.schedule(function()
          perform(method, params, callback)
        end)
      end
    end,
    message = function() end,
    error = function(message)
      server.last_error = message
    end,
    open = function() end,
    review_text = function(_, left, right)
      server.review = { left, right }
    end,
  })
  workspaces[#workspaces + 1] = ws
  server.remote = function(document_id, body)
    server.documents[document_id].text = body
    server.version = server.version + 1
  end
  server.release = function()
    server.hold_edit = false
    local held = server.held
    server.held = {}
    for _, fn in ipairs(held) do
      vim.schedule(fn)
    end
  end
  return ws, server
end

local function attached(ws, buf)
  ws:attach(buf)
  await(function()
    local entry = ws.entries[buf]
    return entry and entry.ack and not entry.blocked and not entry.inflight
  end, 'document attachment is acknowledged')
  return ws.entries[buf]
end

local function settled(ws, entry)
  await(function()
    return not entry.inflight and not entry.reading and not entry.scheduled and entry.ack and entry.latest == entry.ack.text and not entry.blocked
  end, 'local and shared mirrors converge')
end

local function unit()
  for _, pair in ipairs({
    { '', '안녕\n' },
    { 'hello', 'hello\nworld' },
    { 'a\nb', 'a\n' },
    { 'x\n', 'x' },
    { '🙂 alpha\nunchanged\n한국어 omega\n', '🌍 ALPHA\nunchanged\n한국어 OMEGA\n' },
    { 'first\nmiddle\nlast', 'FIRST\nmiddle\nLAST' },
    { 'one\ntwo\n', '' },
  }) do
    local edits = text.edits(pair[1], pair[2])
    same(text.apply(pair[1], edits), pair[2], 'UTF-8 and EOF splices reproduce the intended text')
    for _, edit in ipairs(edits) do
      check(pcall(text.point, pair[1], edit.start) and pcall(text.point, pair[1], edit['end']), 'splice boundaries do not split UTF-8 characters')
    end
  end
  do
    local before = 'first\nmiddle\nlast'
    local edits = text.edits(before, 'FIRST\nmiddle\nLAST')
    same(#edits, 2, 'separate changed lines produce separate splices')
    local buf = source(before)
    local ns = vim.api.nvim_create_namespace('teammates-test-preserved-mark')
    local mark = vim.api.nvim_buf_set_extmark(buf, ns, 1, 2, {})
    vim.api.nvim_buf_call(buf, function()
      text.set_buffer(buf, 'FIRST\nmiddle\nLAST')
    end)
    same(vim.api.nvim_buf_get_extmark_by_id(buf, ns, mark, {}), { 1, 2 }, 'unchanged text retains its extmark position')
  end
  do
    local ws, server = fake()
    local buf, path = source('disk\nkeep\n')
    vim.api.nvim_buf_set_text(buf, 0, 0, 0, 4, { '사람 🌍' })
    local entry = attached(ws, buf)
    same(server.documents[entry.document_id].text, '사람 🌍\nkeep\n', 'attachment captures unsaved UTF-8 text with final LF')
    same(table.concat(vim.fn.readfile(path, 'b'), '\n'), 'disk\nkeep\n', 'attaching does not save the buffer')
    server.hold_edit = true
    vim.api.nvim_buf_set_text(buf, 1, 0, 1, 4, { 'first' })
    await(function()
      return #server.held == 1
    end, 'one local edit is in flight')
    vim.api.nvim_buf_set_text(buf, 1, 5, 1, 5, { ' second' })
    server.release()
    settled(ws, entry)
    same(server.documents[entry.document_id].text, '사람 🌍\nfirst second\n', 'typing while an edit is in flight preserves order')
    local count = 0
    for _, req in ipairs(server.requests) do
      if req.method == 'document.edit' then
        count = count + 1
      end
    end
    server.remote(entry.document_id, '사람 🌍\nfirst second\nremote\n')
    ws:on_event('workspace.changed')
    await(function()
      return text.from_buffer(buf) == server.documents[entry.document_id].text
    end, 'remote changes project into the source buffer')
    vim.wait(30, function()
      return false
    end, 5)
    local after = 0
    for _, req in ipairs(server.requests) do
      if req.method == 'document.edit' then
        after = after + 1
      end
    end
    same(after, count, 'remote projection callbacks never echo a new local operation')
    ws:close()
  end
  do
    local ws, server = fake()
    local buf = source('alpha\nseparator\nomega\n')
    local entry = attached(ws, buf)
    server.hold_edit = true
    vim.api.nvim_buf_set_text(buf, 0, 0, 0, 5, { 'LOCAL' })
    await(function()
      return #server.held == 1
    end, 'stale receipt scenario holds a local request')
    server.remote(entry.document_id, 'alpha\nseparator\nREMOTE\n')
    server.release()
    settled(ws, entry)
    same(text.from_buffer(buf), 'LOCAL\nseparator\nREMOTE\n', 'stale disjoint local edit is rebased without discarding remote work')
    same(server.documents[entry.document_id].text, text.from_buffer(buf), 'rebased local edit reaches the shared document')
    ws:close()
  end
  do
    local ws, server = fake()
    local buf = source('same\n')
    local entry = attached(ws, buf)
    server.hold_edit = true
    vim.api.nvim_buf_set_text(buf, 0, 0, 0, 4, { 'local' })
    await(function()
      return #server.held == 1
    end, 'conflicting request is held')
    server.remote(entry.document_id, 'remote\n')
    server.release()
    await(function()
      return entry.blocked ~= nil
    end, 'overlapping changes pause delivery explicitly')
    same(text.from_buffer(buf), 'local\n', 'conflict does not replace local editor text')
    same(server.documents[entry.document_id].text, 'remote\n', 'conflict does not overwrite the remote change')
    local saved = vim.json.decode(table.concat(vim.fn.readfile(entry.outbox, 'b'), '\n'))
    same(saved.text, 'local\n', 'pending local text is durably preserved outside the source file')
    ws:recover(buf)
    await(function()
      return server.review ~= nil
    end, 'conflict review exposes both versions')
    same(server.review, { 'local\n', 'remote\n' }, 'conflict review has the exact local and remote text')
    vim.api.nvim_buf_set_text(buf, 0, 0, 0, 5, { 'local + remote' })
    ws:reconcile(buf)
    settled(ws, entry)
    same(server.documents[entry.document_id].text, 'local + remote\n', 'explicit reviewed reconciliation submits the chosen result')
    ws:close()
  end
  do
    local ws, server = fake()
    local buf = source('one\n')
    local entry = attached(ws, buf)
    server.lose_reply = true
    vim.api.nvim_buf_set_text(buf, 0, 3, 0, 3, { '!' })
    await(function()
      return entry.retry ~= nil
    end, 'a lost edit receipt is retained for idempotent retry')
    local operation = entry.retry.params.op_id
    ws:attach(buf)
    settled(ws, entry)
    same(server.documents[entry.document_id].text, 'one!\n', 'retry after a lost receipt does not duplicate the edit')
    local ids = {}
    for _, req in ipairs(server.requests) do
      if req.method == 'document.edit' then
        ids[#ids + 1] = req.params.op_id
      end
    end
    same(ids, { operation, operation }, 'retry uses the exact same operation identifier')
    ws:close()
  end
  do
    local ws, server = fake()
    local buf = source('fn 이름() {}\n')
    local entry = attached(ws, buf)
    local result
    ws:comment(buf, 'Please inspect 이름', { line1 = 1, line2 = 1 }, function(err, annotation)
      assert(not err, vim.inspect(err))
      result = annotation
    end)
    await(function()
      return result ~= nil
    end, 'a range comment is created')
    await(function()
      return #vim.api.nvim_buf_get_extmarks(buf, ws.namespace, 0, -1, {}) == 1
    end, 'resolved comment is rendered as an extmark')
    same(result.original.quote, 'fn 이름() {}', 'comment selection uses exact UTF-8 byte boundaries')
    local moved = vim.deepcopy(result.resolution.targets[1])
    moved.start = 3
    server.annotations[result.annotation_id].semantic_resolution = {
      status = 'present',
      confidence = 'inferred',
      targets = { moved },
    }
    server.version = server.version + 1
    ws:on_event('workspace.changed')
    await(function()
      local marks = vim.api.nvim_buf_get_extmarks(buf, ws.namespace, 0, -1, {})
      return #marks == 1 and marks[1][3] == 3
    end, 'comment extmarks prefer the semantic target over the original positional target')
    server.annotations[result.annotation_id].semantic_resolution.status = 'pending'
    server.version = server.version + 1
    ws:on_event('workspace.changed')
    await(function()
      return #vim.api.nvim_buf_get_extmarks(buf, ws.namespace, 0, -1, {}) == 0
    end, 'provisional semantic results are not shown as precise source attachments')
    server.annotations[result.annotation_id].semantic_resolution = nil
    ws:reply(result.annotation_id, 'Reviewed')
    await(function()
      return #server.annotations[result.annotation_id].replies == 1
    end, 'thread replies are persisted')
    ws:resolve(result.annotation_id)
    await(function()
      return server.annotations[result.annotation_id].status == 'resolved'
    end, 'thread workflow can be resolved')
    await(function()
      return #vim.api.nvim_buf_get_extmarks(buf, ws.namespace, 0, -1, {}) == 0
    end, 'resolved threads no longer decorate source text')
    vim.cmd('edit!')
    await(function()
      return entry.blocked ~= nil or not entry.active
    end, 'buffer reload invalidates projection assumptions')
    ws:close()
  end
end

local function agent_review_choices()
  local buf = source('pinned\n')
  local entry = { document_id = 'file', path = 'demo.rs', ack = { text = text.from_buffer(buf) } }
  local state = { ready = true, opts = {}, client = {}, workspace = { entries = { [buf] = entry } } }
  local requests, selection = {}, 1
  function state.workspace:flush(_, done)
    done(nil, entry)
  end
  function state.client:request(method, params, done)
    requests[method] = params
    local responses = {
      ['thread.read'] = { thread_id = 'root', version = 'base' },
      ['document.read'] = { path = entry.path, text = entry.ack.text },
      ['actor.list'] = {
        actors = {
          {
            actor_id = 'a',
            name = 'Code Reviewer',
            model = 'fixture',
            allow_schedules = true,
            allow_drafts = true,
            peers = { 'b' },
            subagents = { 'b' },
          },
        },
      },
      ['responsibility.list'] = {
        items = {
          {
            responsibility_id = 'plan',
            actor_id = 'a',
            revision = 2,
            prompt = 'Review',
            trigger = { kind = 'on_change' },
            active = false,
            running_run_id = vim.NIL,
            blocked = vim.NIL,
          },
        },
        done = true,
      },
      ['responsibility.templates'] = { items = { { template_id = 'reliability', prompt = 'Review' } } },
      ['responsibility.set'] = { active = false },
      ['responsibility.activate'] = { active = true },
      ['thread.fork'] = { thread_id = 'child', version = 'initial' },
      ['agent.start'] = { thread_id = params.thread_id, run_id = 'run' },
      ['agent.get'] = { status = 'completed', actor_id = 'a', answer = 'Done', dependents = {} },
    }
    done(nil, assert(responses[method]))
  end
  local select, message, notify = vim.ui.select, require('teammates.ui').message, vim.notify
  vim.ui.select = function(items, _, done)
    check(items[1].label:find('Code Reviewer', 1, true), 'review choice shows the profile name')
    check(#items == 2 and items[2].label:find('b', 1, true), 'review choice identifies additional recipients')
    done(items[selection], selection)
  end
  require('teammates.ui').message, vim.notify = function() end, function() end
  require('teammates.review').open(state, buf, 'Review')
  same(requests['agent.start'].actor_id, 'a', 'route by profile ID')
  same(requests['agent.start'].thread_id, 'child', 'single reviewer operates on a fresh child')
  check(not requests['agent.start'].limits, 'single reviewer does not enable delegation')
  requests, selection = {}, 2
  require('teammates.review').open(state, buf, 'Review')
  local choices = { 1, 1, 1, 2 }
  vim.ui.select = function(items, _, done)
    done(items[table.remove(choices, 1)])
  end
  require('teammates.review').open(state, buf, nil, true)
  local plan = requests['responsibility.set']
  same(
    { plan.thread_id, plan.file_id, plan.allow_drafts, plan.expected_revision, plan.trigger.kind },
    { 'root', 'file', false, 0, 'on_change' },
    'schedule defaults to read only and inactive'
  )
  check(not requests['responsibility.activate'], 'creation does not activate')
  local confirm = vim.fn.confirm
  for decision = 1, 2 do
    choices = { 2, 2 }
    vim.fn.confirm = function(_, _, default)
      same(default, 1, 'decline by default')
      return decision
    end
    require('teammates.review').open(state, buf, nil, true)
    if decision == 1 then
      check(not requests['responsibility.activate'], 'declined activation is inert')
    end
  end
  vim.fn.confirm = confirm
  same(requests['responsibility.activate'].expected_revision, 2, 'activation requires the inspected revision')
  vim.ui.select, require('teammates.ui').message, vim.notify = select, message, notify
  check(not requests['thread.fork'], 'the owner forks only for scoped subagents')
  local start = requests['agent.start']
  same(
    { start.thread_id, start.version, start.delegate_drafts_only, start.limits.max_delegations },
    { 'root', 'base', true, 3 },
    'coordinator starts on pinned parent and delegates drafts'
  )
end

local function service()
  local binary = vim.env.TEAMMATES_LEGACY_BIN or (vim.env.TEAMMATES_BIN and vim.fn.fnamemodify(vim.env.TEAMMATES_BIN, ':h') .. '/teammates-legacy')
  if not binary or binary == '' then
    return
  end
  local teammates = require('teammates')
  local project = root .. '/service-project'
  vim.fn.mkdir(project, 'p')
  local path, database = project .. '/main.rs', root .. '/service.sqlite3'
  vim.fn.writefile({ 'fn main() { println!("disk"); }' }, path)
  vim.cmd('edit! ' .. vim.fn.fnameescape(path))
  local buf = vim.api.nvim_get_current_buf()
  vim.api.nvim_buf_set_lines(buf, 0, -1, true, { 'fn main() { println!("사람"); }' })
  local initial = text.from_buffer(buf)
  local agent_lines = { '// agent revision', 'fn main() { println!("reviewed"); }', '' }
  vim.env.TEAMMATES_FIXTURE_PLAN = root .. '/edit.json'
  vim.fn.writefile({ vim.json.encode({ lines = agent_lines }) }, vim.env.TEAMMATES_FIXTURE_PLAN)
  teammates.setup({ root = project, db = database, binary = binary })
  for _, command in ipairs({
    'TeammatesAttach',
    'TeammatesAgentReview',
    'TeammatesReviewIntegration',
    'TeammatesApproveIntegration',
    'TeammatesResolveIntegration',
    'TeammatesRejectIntegration',
    'TeammatesContext',
    'TeammatesAskSelection',
    'TeammatesContextSelection',
    'TeammatesComment',
    'TeammatesThreads',
    'TeammatesReply',
    'TeammatesResolve',
    'TeammatesUndo',
    'TeammatesRedo',
    'TeammatesSyncExport',
    'TeammatesSyncImport',
    'TeammatesRecover',
    'TeammatesReconcile',
  }) do
    check(vim.fn.exists(':' .. command) == 2, command .. ' command is installed')
  end
  teammates.attach()
  await(function()
    local document = teammates.status().workspace.documents[buf]
    return document and document.document_id and not document.pending and not document.blocked
  end, 'real service attaches an unsaved document')
  local document_id = teammates.status().workspace.documents[buf].document_id
  local function rpc(method, params)
    local done, failure, value
    teammates.request(method, params, function(err, result)
      failure, value, done = err, result, true
    end)
    await(function()
      return done
    end, method .. ' receives a response')
    assert(not failure, method .. ': ' .. vim.inspect(failure))
    return value
  end
  same(rpc('document.read', { document_id = document_id }).text, initial, 'real service persists unsaved attachment text')
  vim.api.nvim_buf_set_text(buf, 0, 0, 0, 0, { '// 🌍', '' })
  local edited = text.from_buffer(buf)
  local flushed
  teammates.flush(function(err)
    assert(not err, vim.inspect(err))
    flushed = true
  end, buf)
  await(function()
    return flushed
  end, 'continuous edit is durably acknowledged')
  same(rpc('document.read', { document_id = document_id }).text, edited, 'real service receives granular Unicode edits')
  teammates.undo()
  await(function()
    return text.from_buffer(buf) == initial
  end, 'selective CRDT undo projects into the editor')
  teammates.redo()
  await(function()
    return text.from_buffer(buf) == edited
  end, 'selective CRDT redo restores the local change')
  teammates.comment('A persistent comment', { line1 = 2, line2 = 2 })
  await(function()
    return teammates.status().workspace.last_annotation ~= nil
  end, 'real service stores an annotation')
  local annotation = teammates.status().workspace.last_annotation
  local username = teammates.status().username
  check(type(username) == 'string' and #username > 0, 'local owner reports a username')
  teammates.reply(annotation .. ' Reviewed offline')
  await(function()
    local doc = teammates.status().workspace.documents[buf]
    for _, thread in ipairs(doc.annotations) do
      if thread.annotation_id == annotation and #thread.replies > 0 then
        same(thread.author, username, 'owner attributes the initial comment')
        same(thread.replies[1].author, username, 'owner attributes the reply')
        return true
      end
    end
    return false
  end, 'real thread reply is rendered from durable state')
  local selection
  teammates.context({ line1 = 2, line2 = 2 }, function(page)
    selection = page
  end)
  await(function()
    return selection ~= nil
  end, 'selection context received')
  same(selection.root.text, vim.api.nvim_buf_get_lines(buf, 1, 2, true)[1], 'context contains only the selected line')
  same(selection.threads[1].annotation_id, annotation, 'selection finds paired discussion')
  same(selection, rpc('context.selection', selection.context.seed), 'editor and native API use the same selection')
  local packet = root .. '/replica-packet.json'
  teammates.sync_export(packet)
  await(function()
    return uv.fs_stat(packet) ~= nil
  end, 'offline workspace packet is exported')
  teammates.sync_import(packet)
  await(function()
    return teammates.status().workspace.last_import ~= nil
  end, 'packet can be imported idempotently')
  same(text.from_buffer(buf), edited, 'self-import never duplicates local edits')
  local peer_root = root .. '/peer-project'
  vim.fn.mkdir(peer_root, 'p')
  vim.fn.writefile({ 'fn main() { println!("disk"); }' }, peer_root .. '/main.rs')
  local peer = Transport.new({ cmd = { binary, 'serve', '--root', peer_root, '--db', root .. '/peer.sqlite3' } })
  peers[#peers + 1] = peer
  assert(peer:start())
  local function peer_rpc(method, params)
    local done, failure, value
    peer:request(method, params, function(err, result)
      failure, value, done = err, result, true
    end)
    await(function()
      return done
    end, 'peer ' .. method .. ' receives a response')
    assert(not failure, method .. ': ' .. vim.inspect(failure))
    return value
  end
  peer_rpc('hello', {})
  local envelope = vim.json.decode(table.concat(vim.fn.readfile(packet, 'b'), '\n'))
  peer_rpc('workspace.import', { op_id = Workspace.operation_id(), envelope = envelope })
  local peer_base = peer_rpc('document.read', { document_id = document_id })
  same(peer_base.text, edited, 'a fresh offline replica adopts the exported shared document')
  same(peer_rpc('annotation.read', { annotation_id = annotation }).body, 'A persistent comment', 'annotations travel with explicit replica packets')
  vim.api.nvim_set_current_buf(buf)
  vim.api.nvim_buf_set_text(buf, 0, 0, 0, 0, { '// local', '' })
  flushed = false
  teammates.flush(function(err)
    assert(not err, vim.inspect(err))
    flushed = true
  end, buf)
  await(function()
    return flushed
  end, 'first replica records its disconnected local edit')
  peer_rpc('document.edit', {
    op_id = Workspace.operation_id(),
    document_id = document_id,
    base_version = peer_base.version,
    edits = { { start = #peer_base.text, ['end'] = #peer_base.text, text = '// remote\n' } },
    origin = 'editor:peer',
  })
  local remote_packet = root .. '/remote-packet.json'
  vim.fn.writefile({ vim.json.encode(peer_rpc('workspace.export', {})) }, remote_packet)
  teammates.sync_import(remote_packet)
  local merged = '// local\n' .. edited .. '// remote\n'
  await(function()
    return text.from_buffer(buf) == merged
  end, 'offline concurrent edits converge through explicit import')
  teammates.undo()
  await(function()
    return text.from_buffer(buf) == edited .. '// remote\n'
  end, 'selective undo preserves the imported remote edit')
  teammates.redo()
  await(function()
    return text.from_buffer(buf) == merged
  end, 'redo preserves the concurrent remote edit')
  peer_rpc('workspace.import', { op_id = Workspace.operation_id(), envelope = rpc('workspace.export', {}) })
  same(peer_rpc('document.read', { document_id = document_id }).text, merged, 'both replicas converge after bidirectional packet exchange')
  edited = merged
  local peer_pid = peer.process.pid
  peer:stop()
  await(function()
    return not uv.kill(peer_pid, 0)
  end, 'the second replica shuts down cleanly')
  vim.api.nvim_set_current_buf(buf)
  teammates.comment('@teammates Please revise this function.', { line1 = 3, line2 = 3 })
  await(function()
    local state = teammates.status()
    return state.last_assignment
      and state.latest_proposal
      and state.proposals[state.latest_proposal]
      and state.proposals[state.latest_proposal].document_id == document_id
  end, 'an explicit mention dispatches a reviewed canonical-document task')
  local proposal = teammates.status().latest_proposal
  same(teammates.status().last_assignment.mode, 'review', 'annotation assignments default to reviewed proposals')
  same(text.from_buffer(buf), edited, 'a completed assigned task does not apply before review approval')
  teammates.apply(proposal)
  local agent_text = table.concat(agent_lines, '\n')
  await(function()
    return teammates.status().proposals[proposal].status == 'applied' and text.from_buffer(buf) == agent_text
  end, 'reviewed annotation proposal commits through the canonical CRDT endpoint')
  edited = agent_text
  vim.api.nvim_set_current_buf(buf)
  teammates.rebind(annotation, { line1 = 2, line2 = 2 })
  await(function()
    for _, thread in ipairs(teammates.status().workspace.documents[buf].annotations) do
      if thread.annotation_id == annotation and #(thread.resolution.claim_ids or {}) > 0 then
        return true
      end
    end
    return false
  end, 'an explicit source selection creates a durable rebinding claim')
  teammates.assign(annotation, { mode = 'direct' })
  await(function()
    local state = teammates.status()
    return state.last_assignment
      and state.last_assignment.mode == 'direct'
      and type(state.last_grant) == 'string'
      and state.latest_proposal ~= proposal
      and state.proposals[state.latest_proposal].status == 'applied'
  end, 'explicit direct assignment obtains a scoped grant and applies its canonical proposal')
  teammates.revoke()
  await(function()
    return teammates.status().last_grant == nil
  end, 'the most recent direct-edit permission can be revoked from Lua')
  same(vim.fn.readfile(path), { 'fn main() { println!("disk"); }' }, 'shared editing leaves disk materialization untouched')
  vim.api.nvim_set_current_buf(buf)
  local parent = rpc('thread.read', {})
  local child = rpc('thread.fork', { op_id = Workspace.operation_id(), version = parent.version })
  local reviewed = '// child edit 🌐\n' .. edited
  rpc('document.replace', {
    op_id = Workspace.operation_id(),
    thread_id = child.thread_id,
    document_id = document_id,
    base_version = child.version,
    text = reviewed,
  })
  vim.cmd('TeammatesReviewIntegration')
  await(function()
    return vim.api.nvim_buf_get_name(0):match('/verified$')
  end, 'review opens the verified child diff')
  same(text.from_buffer(vim.api.nvim_get_current_buf()), reviewed, 'preview preserves Unicode and final newline')
  same(text.from_buffer(buf), edited, 'opening review leaves the parent unchanged')
  local select = vim.ui.select
  vim.ui.select = function(items, _, done)
    done(items[1], 1)
  end
  vim.cmd('TeammatesApproveIntegration')
  same(rpc('document.read', { document_id = document_id }).text, edited, 'cancelling approval is a no-op')
  vim.ui.select = function(items, _, done)
    done(items[2], 2)
  end
  vim.cmd('TeammatesApproveIntegration')
  vim.ui.select = select
  await(function()
    return text.from_buffer(buf) == reviewed
  end, 'explicit approval updates the parent buffer')
  same(vim.fn.readfile(path), { 'fn main() { println!("disk"); }' }, 'integration leaves disk unchanged')
  edited = reviewed
  vim.cmd('tabclose')
  local base = rpc('thread.read', {})
  local competing = rpc('thread.fork', { op_id = Workspace.operation_id(), version = base.version })
  rpc('document.replace', {
    thread_id = competing.thread_id,
    op_id = Workspace.operation_id(),
    document_id = document_id,
    base_version = competing.version,
    text = '// incoming\n' .. edited,
  })
  vim.api.nvim_buf_set_lines(buf, 0, 0, true, { '// local' })
  local ready = false
  teammates.flush(function(err)
    assert(not err, vim.inspect(err))
    ready = true
  end, buf)
  await(function()
    return ready
  end, 'competing parent edit acknowledged')
  vim.cmd('TeammatesReviewIntegration')
  await(function()
    return vim.api.nvim_buf_get_name(0):match('/resolve$')
  end, 'conflict opens an editable buffer')
  local resolution = vim.api.nvim_get_current_buf()
  check(vim.bo[resolution].modifiable and text.from_buffer(resolution):find('<<<<<<< Teammates parent', 1, true), 'unresolved preview includes parent marker')
  local resolved = '// reconciled\n' .. edited
  local lines, eol = text.lines(resolved)
  vim.api.nvim_buf_set_lines(resolution, 0, -1, true, lines)
  vim.bo[resolution].endofline = eol
  vim.cmd('TeammatesResolveIntegration')
  await(function()
    return vim.api.nvim_buf_get_name(0):match('/verified$')
  end, 'resolved candidate gets a new verified preview')
  same(text.from_buffer(vim.api.nvim_get_current_buf()), resolved, 'resolution survives verification')
  same(text.from_buffer(buf), '// local\n' .. edited, 'resolution needs separate approval')
  vim.ui.select = function(items, _, done)
    done(items[2], 2)
  end
  vim.cmd('TeammatesApproveIntegration')
  vim.ui.select = select
  await(function()
    return text.from_buffer(buf) == resolved
  end, 'approved resolution reached the parent')
  edited = resolved
  vim.cmd('tabclose')
  vim.cmd('tabclose')
  local pid = teammates.status().sidecar_pid
  teammates.stop()
  await(function()
    return not uv.kill(pid, 0)
  end, 'workspace sidecar shuts down')
  teammates.setup({ root = project, db = database, binary = binary })
  same(rpc('document.read', { document_id = document_id }).text, edited, 'shared edits survive process restart')
  same(rpc('annotation.read', { annotation_id = annotation }).body, 'A persistent comment', 'annotations survive process restart')
  teammates.stop()
end

local ok, failure = xpcall(function()
  unit()
  agent_review_choices()
  service()
end, debug.traceback)
for _, ws in ipairs(workspaces) do
  ws:close()
end
for _, peer in ipairs(peers) do
  peer:stop()
end
if package.loaded.teammates then
  require('teammates').stop()
end
if not ok then
  io.stderr:write(failure .. '\nFixtures retained at ' .. root .. '\n')
  vim.cmd('cquit 1')
else
  vim.fn.delete(root, 'rf')
  print(('Teammates shared workspace checks passed: %d'):format(checks))
  vim.cmd('qa!')
end
