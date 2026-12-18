local M = {}
local ui = require('teammates.ui')
local text = require('teammates.text')
local operation = require('teammates.workspace').operation_id
local reviews = {}

local function actor_label(actor, id)
  if type(actor) == 'table' and type(actor.name) == 'string' then
    return actor.name .. ' · ' .. id
  end
  return id
end

local function profile_label(actor)
  local label = actor_label(actor, actor.actor_id)
  return actor.model and actor.model ~= '' and label .. ' · ' .. actor.model or label
end

local function request(target, method, params, done)
  if target.client ~= target.state.client or not target.state.ready then
    return ui.error('Connection changed. Reopen the review.')
  end
  target.client:request(method, params, function(err, value)
    if err then
      return ui.error(err.message or err.code)
    end
    if target.client ~= target.state.client then
      return ui.error('Connection changed. Reopen the review.')
    end
    done(value)
  end)
end

local function current(target)
  local ws = target.state.workspace
  local entry = ws.entries[target.buf]
  if
    target.client ~= target.state.client
    or entry ~= target.entry
    or entry.blocked
    or not vim.api.nvim_buf_is_loaded(target.buf)
    or (ws.shared and #ws.shared.queue > 0)
    or not entry.ack
    or text.from_buffer(target.buf) ~= entry.ack.text
  then
    ui.error('Synchronize the source file and reopen the review.')
    return false
  end
  return true
end

local function pane(content, label, editable)
  local buf = vim.api.nvim_create_buf(false, true)
  vim.api.nvim_buf_set_name(buf, 'teammates://integration/' .. operation() .. '/' .. label)
  vim.bo[buf].bufhidden = 'wipe'
  vim.bo[buf].swapfile = false
  vim.bo[buf].fixendofline = false
  local lines, eol = text.lines(content)
  vim.api.nvim_buf_set_lines(buf, 0, -1, true, lines)
  vim.bo[buf].endofline = eol
  vim.bo[buf].modifiable = editable
  vim.api.nvim_win_set_buf(0, buf)
  vim.cmd('diffthis')
  return buf
end

local function preview(target, candidate)
  local handle = { thread_id = candidate.thread_id, candidate_id = candidate.candidate_id }
  if not current(target) then
    return
  end
  if candidate.file_id ~= target.file or candidate.target_path ~= target.entry.path or candidate.target_text ~= text.from_buffer(target.buf) then
    return ui.error('The parent changed. Refresh before reviewing.')
  end
  local conflict = candidate.status == 'conflict'
  local function display(proof)
    if not current(target) then
      return
    end
    if proof and (proof.evidence.content_hash ~= vim.fn.sha256(candidate.text) or proof.evidence.candidate_id ~= handle.candidate_id) then
      return ui.error('The verified change differs from the preview.')
    end
    vim.cmd('tabnew')
    pane(candidate.target_text, 'parent', false)
    vim.cmd('rightbelow vsplit')
    local buf = pane(candidate.text, conflict and 'resolve' or 'verified', conflict)
    reviews[buf] = { target = target, candidate = candidate, handle = handle, proof = proof, operation = operation() }
    vim.api.nvim_create_autocmd('BufWipeout', {
      buffer = buf,
      once = true,
      callback = function()
        reviews[buf] = nil
      end,
    })
    local path = candidate.path == candidate.target_path and candidate.path or candidate.target_path .. ' → ' .. candidate.path
    local action = conflict and 'Edit the right pane and use :TeammatesResolveIntegration'
      or 'Snapshot verified. Use :TeammatesApproveIntegration in the right pane.'
    if type(candidate.draft) == 'table' then
      local author = candidate.draft.profile_actor_id and 'Subagent · ' .. candidate.draft.profile_actor_id or 'Agent draft'
      ui.message(actor_label(candidate.draft.actor, author) .. ' for ' .. path, candidate.draft.reason)
      action = action .. ' Use :TeammatesRejectIntegration to reject the draft.'
    end
    vim.notify('Teammates · ' .. path .. '\n' .. action)
  end
  if conflict then
    display(nil)
  else
    request(target, 'integration.verify', handle, display)
  end
end

local function prepare(target, item)
  if not current(target) then
    return
  end
  request(target, 'integration.prepare', {
    thread_id = target.thread,
    file_id = target.file,
    source_thread_id = item.source_thread_id,
    proposal_id = item.proposal_id,
  }, function(candidate)
    preview(target, candidate)
  end)
end

local function choose(target, items, after)
  request(target, 'integration.list', { thread_id = target.thread, file_id = target.file, after = after }, function(page)
    vim.list_extend(items, page.items)
    if not page.done then
      return choose(target, items, page.next)
    end
    if #items == 0 then
      return vim.notify('No pending drafts or child edits for this file.')
    end
    if #items == 1 then
      return prepare(target, items[1])
    end
    vim.ui.select(items, {
      prompt = 'Review child changes',
      format_item = function(item)
        local label = type(item.actor_id) == 'string' and actor_label(item.actor, item.actor_id) .. ' · ' .. item.run_id or 'Child edit'
        return label .. ' · ' .. item.source_thread_id
      end,
    }, function(item)
      if item then
        prepare(target, item)
      end
    end)
  end)
end

local function watch(target, run)
  if target.client ~= target.state.client or target.client.closed then
    return
  end
  request(target, 'jobs.get', { thread_id = run.thread_id, run_id = run.run_id }, function(result)
    if result.status == 'running' then
      vim.defer_fn(function()
        watch(target, run)
      end, 1000)
      return
    end
    if result.status ~= 'completed' then
      return ui.error('Agent run ' .. run.run_id .. ' ' .. result.status)
    end
    ui.message('Teammate · ' .. actor_label(result.actor, result.actor_id), result.answer)
    local available = type(result.draft) == 'table'
    for _, child in ipairs(result.dependents or {}) do
      available = available or type(child.proposal_id) == 'string'
    end
    vim.notify(
      available and 'Draft available. Use :TeammatesReviewIntegration from the parent file.' or 'Agent review complete. Use :Teammates for the answer.'
    )
  end)
end

local function start(target, prompt)
  request(target, 'jobs.actors', {}, function(result)
    if #result.actors == 0 then
      return ui.error('Configure TEAMMATES_ACP_CONFIG on the owner first.')
    end
    local choices = {}
    for _, actor in ipairs(result.actors) do
      local label = profile_label(actor)
      table.insert(choices, { actor_id = actor.actor_id, label = label })
      local targets = vim.list_extend(vim.deepcopy(actor.peers or {}), actor.subagents or {})
      if #targets > 0 then
        table.insert(choices, {
          actor_id = actor.actor_id,
          coordinated = true,
          label = label .. ' · Coordinate up to 3 additional runs with ' .. table.concat(vim.fn.uniq(vim.fn.sort(targets)), ', '),
        })
      end
    end
    vim.ui.select(choices, {
      prompt = 'Choose agents authorized to receive this file, its history and questions',
      format_item = function(actor)
        return actor.label
      end,
    }, function(actor)
      if not actor or not current(target) then
        return
      end
      if target.pinned ~= text.from_buffer(target.buf) then
        return ui.error('The file changed. Request another review.')
      end
      local function launch(scope)
        if not current(target) or target.pinned ~= text.from_buffer(target.buf) then
          return ui.error('The file changed. Request another review.')
        end
        local params =
          { actor_id = actor.actor_id, op_id = operation(), thread_id = scope.thread_id, frontiers = scope.frontiers, file_id = target.file, prompt = prompt }
        if actor.coordinated then
          params.limits = { max_delegations = 3 }
          params.delegate_drafts_only = true
        end
        request(target, 'jobs.submit', params, function(run)
          ui.message('Agent review started', run.run_id .. '\n' .. run.thread_id)
          watch(target, run)
        end)
      end
      if actor.coordinated then
        launch({ thread_id = target.thread, frontiers = target.frontiers })
      else
        request(target, 'thread.fork', { op_id = operation(), frontiers = target.frontiers }, launch)
      end
    end)
  end)
end

local function select_item(title, items, done)
  vim.ui.select(items, {
    prompt = title,
    format_item = function(item)
      return item.label
    end,
  }, function(item)
    if item then
      done(item)
    end
  end)
end

local function create_plan(target)
  request(target, 'jobs.actors', {}, function(profiles)
    local choices = {}
    for _, actor in ipairs(profiles.actors) do
      if actor.allow_schedules then
        local name = profile_label(actor)
        table.insert(choices, { label = name .. ' · read only', actor = actor.actor_id, draft = false })
        if actor.allow_drafts then
          table.insert(choices, { label = name .. ' · draft in a child Thread', actor = actor.actor_id, draft = true })
        end
      end
    end
    if #choices == 0 then
      return ui.error('Set allow_schedules on an agent profile on the owner first.')
    end
    select_item('Choose the agent and permissions', choices, function(actor)
      request(target, 'jobs.responsibility.templates', {}, function(templates)
        for _, item in ipairs(templates.items) do
          item.label = item.template_id .. ' · ' .. item.prompt
        end
        select_item('Choose a responsibility template', templates.items, function(template)
          local options = {
            { label = 'Manual only', trigger = { kind = 'manual' } },
            { label = 'After file changes · 30 seconds quiet', trigger = { kind = 'on_change', debounce_seconds = 30 } },
            { label = 'Every 24 hours', trigger = { kind = 'interval', every_seconds = 86400 } },
            { label = 'Friday at 09:00 · choose time zone', trigger = { kind = 'weekly', weekday = 5, hour = 9, minute = 0 } },
          }
          select_item('Save an inactive responsibility', options, function(option)
            local function save()
              if not current(target) then
                return
              end
              request(target, 'jobs.responsibility.set', {
                op_id = operation(),
                thread_id = target.thread,
                file_id = target.file,
                actor_id = actor.actor,
                allow_drafts = actor.draft,
                template_id = template.template_id,
                trigger = option.trigger,
                expected_revision = 0,
              }, function()
                vim.notify('Saved inactive. Reopen :TeammatesResponsibilities to run once or activate.')
              end)
            end
            if option.trigger.kind == 'weekly' then
              vim.ui.input({ prompt = 'IANA time zone: ', default = 'UTC' }, function(zone)
                if not zone or not zone:find('%S') then
                  return
                end
                option.trigger.timezone = vim.trim(zone)
                save()
              end)
            else
              save()
            end
          end)
        end)
      end)
    end)
  end)
end

local function inspect_result(target, plan)
  local last = plan.last
  local function show(answer, draft)
    local label = plan.actor_id .. ' · ' .. last.status .. ' · revision ' .. last.revision
    local detail = 'Earlier triggers combined: ' .. last.coalesced .. '\n' .. answer
    if type(draft) == 'table' then
      detail = detail .. '\nInspect the draft with :TeammatesReviewIntegration.'
    end
    ui.message(label, detail)
    ui.open()
  end
  if type(last.run_id) ~= 'string' then
    return show(last.denial)
  end
  request(target, 'jobs.get', { thread_id = last.run_thread_id, run_id = last.run_id }, function(run)
    show(type(run.answer) == 'string' and run.answer or '', run.draft)
  end)
end

local function manage_plan(target, plan)
  local actions = {}
  if plan.last then
    table.insert(actions, { label = 'Inspect latest result', method = 'inspect' })
  end
  local running = type(plan.running_run_id) == 'string'
  if plan.active or running then
    table.insert(actions, { label = 'Pause and cancel any active run', method = 'pause' })
  end
  if not running then
    table.insert(actions, { label = 'Run once', method = 'run' })
    if not plan.active and plan.trigger.kind ~= 'manual' then
      table.insert(actions, { label = 'Activate', method = 'activate' })
    end
    if plan.last and plan.last.revision == plan.revision then
      table.insert(actions, { label = 'Approve revised instructions', method = 'approve_feedback' })
    end
  end
  local rule = vim.json.encode(plan.trigger)
  select_item(plan.actor_id .. ' · ' .. rule, actions, function(action)
    if action.method == 'inspect' then
      return inspect_result(target, plan)
    end
    local params = { op_id = operation(), thread_id = target.thread, responsibility_id = plan.responsibility_id, expected_revision = plan.revision }
    local function submit()
      if not current(target) then
        return
      end
      request(target, 'jobs.responsibility.' .. action.method, params, function(result)
        local status = type(result.blocked) == 'string' and result.blocked or result.status or (result.active and 'active' or 'inactive')
        vim.notify('Teammates · ' .. (type(result.denial) == 'string' and result.denial or status))
      end)
    end
    if action.method == 'pause' then
      return submit()
    end
    local function confirm()
      local detail = table.concat({
        action.label .. ' for ' .. target.entry.path .. '?',
        plan.actor_id .. ' may receive this file and its history.',
        plan.allow_drafts and 'Drafts require human review.' or 'Read only.',
        action.method == 'run' and 'One run' or rule,
        params.prompt or plan.prompt,
      }, '\n')
      if vim.fn.confirm(detail, '&Cancel\n&Confirm', 1) == 2 then
        submit()
      end
    end
    if action.method == 'approve_feedback' then
      vim.ui.input({ prompt = 'Replace the instructions for future runs: ', default = plan.prompt }, function(value)
        if not value or not value:find('%S') or value == plan.prompt then
          return
        end
        params.occurrence_id, params.prompt = plan.last.occurrence_id, value
        confirm()
      end)
    else
      confirm()
    end
  end)
end

local function responsibilities(target, items, after)
  request(target, 'jobs.responsibility.list', { thread_id = target.thread, file_id = target.file, after = after }, function(page)
    for _, plan in ipairs(page.items) do
      local status = type(plan.blocked) == 'string' and plan.blocked or (plan.active and 'active' or 'inactive')
      local next_at = type(plan.next_at) == 'number' and type(plan.blocked) ~= 'string' and ' · next ' .. os.date('%c', plan.next_at) or ''
      local label = table.concat({ plan.actor_id, plan.trigger.kind, status .. next_at, plan.last and plan.last.status or 'never run', plan.prompt }, ' · ')
      table.insert(items, { label = label, plan = plan })
    end
    if not page.done then
      return responsibilities(target, items, page.next)
    end
    select_item('Responsibilities for ' .. target.entry.path, items, function(item)
      if item.plan then
        return manage_plan(target, item.plan)
      end
      create_plan(target)
    end)
  end)
end

function M.open(state, buf, prompt, manage)
  if state.opts.server or not buf or ((prompt or manage) and state.opts.thread_id) then
    return ui.error('Open a source file on the private owner. Start teammates from the default Thread.')
  end
  if prompt and not prompt:find('%S') then
    return ui.error('Provide review instructions.')
  end
  state.workspace:flush(buf, function(err, entry)
    if err then
      return ui.error(err.message or err.code)
    end
    local target = { state = state, buf = buf, entry = entry, file = entry.document_id, client = state.client }
    if not current(target) then
      return
    end
    request(target, 'thread.read', {}, function(head)
      target.thread, target.frontiers = head.thread_id, head.frontiers
      if manage then
        responsibilities(target, { { label = 'New responsibility' } }, 0)
      elseif prompt then
        request(target, 'document.read', { document_id = target.file, frontiers = head.frontiers }, function(pinned)
          if not current(target) then
            return
          end
          if pinned.text ~= text.from_buffer(target.buf) or pinned.path ~= entry.path then
            return ui.error('Refresh the synchronized file before sending it to a teammate.')
          end
          target.pinned = pinned.text
          start(target, prompt)
        end)
      else
        choose(target, {}, 0)
      end
    end)
  end)
end

function M.decide(action)
  local buf = vim.api.nvim_get_current_buf()
  local review = reviews[buf]
  if not review then
    return ui.error('Focus the right pane of an integration preview.')
  end
  local target, candidate = review.target, review.candidate
  if not current(target) then
    return
  end
  if action == 'resolve' then
    if review.proof then
      return ui.error('No conflict in this preview.')
    end
    local submitted = text.from_buffer(buf)
    request(target, 'integration.resolve', vim.tbl_extend('force', review.handle, { text = submitted }), function(result)
      if result.text ~= submitted then
        return ui.error('The resolution changed during verification.')
      end
      preview(target, result)
    end)
    return
  end
  local approve = action == 'approve'
  if approve and (not review.proof or text.from_buffer(buf) ~= candidate.text) then
    return ui.error('Resolve the conflict and review the verified result first.')
  end
  if not approve and type(candidate.draft) ~= 'table' then
    return ui.error('Close this preview to leave the child unchanged.')
  end
  local question = approve and 'Apply ' .. candidate.path .. ' and close the child to further integrations?' or 'Reject this agent draft?'
  vim.ui.select({ 'Cancel', approve and 'Approve' or 'Reject' }, { prompt = question }, function(_, index)
    if index ~= 2 or not current(target) or reviews[buf] ~= review or vim.api.nvim_get_current_buf() ~= buf then
      return
    end
    if approve then
      request(
        target,
        'integration.commit',
        vim.tbl_extend('force', review.handle, { op_id = review.operation, verification_id = review.proof.verification_id }),
        function(result)
          reviews[buf] = nil
          target.state.workspace:on_event('workspace.changed')
          ui.message('Integrated into the shared Thread', result.delta_id)
          vim.notify('Teammates · Integrated ' .. result.path .. '. Disk unchanged.')
        end
      )
    else
      request(target, 'integration.reject', review.handle, function()
        reviews[buf] = nil
        vim.notify('Teammates · Draft rejected.')
      end)
    end
  end)
end

return M
