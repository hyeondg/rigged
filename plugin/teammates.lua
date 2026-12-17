if vim.g.loaded_teammates then
  return
end
vim.g.loaded_teammates = true

local function action(name, fn, opts)
  vim.api.nvim_create_user_command(name, function(args)
    require('teammates')[fn](args.args)
  end, opts or {})
end

action('Teammates', 'open')
vim.api.nvim_create_user_command('TeammatesAsk', function(args)
  require('teammates').ask(args.args, args.range > 0 and { line1 = args.line1, line2 = args.line2 } or nil)
end, { nargs = '*', range = true })
vim.api.nvim_create_user_command('TeammatesContext', function(args)
  require('teammates').context({ line1 = args.line1, line2 = args.line2 })
end, { range = true })
action('TeammatesShared', 'shared')
action('TeammatesSessions', 'sessions')
action('TeammatesResume', 'resume', { nargs = 1 })
action('TeammatesReview', 'review', { nargs = '?' })
action('TeammatesApply', 'apply', { nargs = '?' })
action('TeammatesReject', 'reject', { nargs = '?' })
action('TeammatesCancel', 'cancel', { nargs = '?' })
action('TeammatesSearch', 'search', { nargs = '*' })
action('TeammatesAttach', 'attach')
action('TeammatesThreads', 'threads')
action('TeammatesThreadHistory', 'thread_history')
action('TeammatesForkThread', 'fork_thread')
action('TeammatesResponsibilities', 'responsibilities')
action('TeammatesNativeReview', 'native_review', { nargs = '+' })
action('TeammatesReviewIntegration', 'review_integration')
for _, decision in ipairs({ 'Resolve', 'Approve', 'Reject' }) do
  vim.api.nvim_create_user_command('Teammates' .. decision .. 'Integration', function()
    require('teammates.review').decide(decision:lower())
  end, {})
end
action('TeammatesSemanticStatus', 'semantic_status')
action('TeammatesReply', 'reply', { nargs = '*' })
action('TeammatesResolve', 'resolve', { nargs = '?' })
action('TeammatesReopen', 'reopen', { nargs = '?' })
action('TeammatesAgent', 'agent', { nargs = '?' })
action('TeammatesAssign', 'assign', { nargs = '?' })
action('TeammatesRevoke', 'revoke', { nargs = '?' })
action('TeammatesUndo', 'undo')
action('TeammatesRedo', 'redo')
action('TeammatesSyncExport', 'sync_export', { nargs = '?', complete = 'file' })
action('TeammatesSyncImport', 'sync_import', { nargs = '?', complete = 'file' })
action('TeammatesRecover', 'recover')
action('TeammatesReconcile', 'reconcile')
vim.api.nvim_create_user_command('TeammatesComment', function(args)
  require('teammates').comment(args.args, { line1 = args.line1, line2 = args.line2 })
end, { nargs = '*', range = true })
vim.api.nvim_create_user_command('TeammatesAssignDirect', function(args)
  require('teammates').assign(args.args, { mode = 'direct' })
end, { nargs = '?' })
vim.api.nvim_create_user_command('TeammatesRebind', function(args)
  require('teammates').rebind(args.args, { line1 = args.line1, line2 = args.line2 })
end, { nargs = '?', range = true })

-- Invoke after leaving characterwise visual mode. Marks are byte columns.
local function visual_range()
  if vim.fn.visualmode() ~= 'v' then
    error('Use a characterwise visual selection')
  end
  local a, b = vim.api.nvim_buf_get_mark(0, '<'), vim.api.nvim_buf_get_mark(0, '>')
  if a[1] == 0 or b[1] == 0 then
    error('Select text first')
  end
  local line = vim.api.nvim_buf_get_lines(0, b[1] - 1, b[1], true)[1]
  local last = math.min(#line, b[2])
  if vim.o.selection ~= 'exclusive' then
    last = last + #vim.fn.strcharpart(line:sub(last + 1), 0, 1)
  end
  return {
    start = vim.api.nvim_buf_get_offset(0, a[1] - 1) + a[2],
    ['end'] = vim.api.nvim_buf_get_offset(0, b[1] - 1) + last,
  }
end

vim.api.nvim_create_user_command('TeammatesCommentSelection', function(args)
  require('teammates').comment(args.args, visual_range())
end, { nargs = '*', range = true })
vim.api.nvim_create_user_command('TeammatesContextSelection', function()
  require('teammates').context(visual_range())
end, { range = true })
vim.api.nvim_create_user_command('TeammatesAskSelection', function(args)
  require('teammates').ask(args.args, visual_range())
end, { nargs = '*', range = true })
