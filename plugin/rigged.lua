if vim.g.loaded_rigged then
  return
end
vim.g.loaded_rigged = true

local function action(name, fn, opts)
  vim.api.nvim_create_user_command(name, function(args)
    require('rigged')[fn](args.args)
  end, opts or {})
end

action('Rigged', 'open')
vim.api.nvim_create_user_command('RiggedAsk', function(args)
  require('rigged').ask(args.args, args.range > 0 and { line1 = args.line1, line2 = args.line2 } or nil)
end, { nargs = '*', range = true })
vim.api.nvim_create_user_command('RiggedContext', function(args)
  require('rigged').context({ line1 = args.line1, line2 = args.line2 })
end, { range = true })
action('RiggedShared', 'shared')
action('RiggedSessions', 'sessions')
action('RiggedResume', 'resume', { nargs = 1 })
action('RiggedReview', 'review', { nargs = '?' })
action('RiggedApply', 'apply', { nargs = '?' })
action('RiggedReject', 'reject', { nargs = '?' })
action('RiggedCancel', 'cancel', { nargs = '?' })
action('RiggedSearch', 'search', { nargs = '*' })
action('RiggedAttach', 'attach')
action('RiggedThreads', 'threads')
action('RiggedForkThread', 'fork_thread')
action('RiggedResponsibilities', 'responsibilities')
action('RiggedNativeReview', 'native_review', { nargs = '+' })
action('RiggedReviewIntegration', 'review_integration')
for _, decision in ipairs({ 'Resolve', 'Approve', 'Reject' }) do
  vim.api.nvim_create_user_command('Rigged' .. decision .. 'Integration', function()
    require('rigged.review').decide(decision:lower())
  end, {})
end
action('RiggedSemanticStatus', 'semantic_status')
action('RiggedReply', 'reply', { nargs = '*' })
action('RiggedResolve', 'resolve', { nargs = '?' })
action('RiggedReopen', 'reopen', { nargs = '?' })
action('RiggedAgent', 'agent', { nargs = '?' })
action('RiggedAssign', 'assign', { nargs = '?' })
action('RiggedRevoke', 'revoke', { nargs = '?' })
action('RiggedUndo', 'undo')
action('RiggedRedo', 'redo')
action('RiggedSyncExport', 'sync_export', { nargs = '?', complete = 'file' })
action('RiggedSyncImport', 'sync_import', { nargs = '?', complete = 'file' })
action('RiggedRecover', 'recover')
action('RiggedReconcile', 'reconcile')
vim.api.nvim_create_user_command('RiggedComment', function(args)
  require('rigged').comment(args.args, { line1 = args.line1, line2 = args.line2 })
end, { nargs = '*', range = true })
vim.api.nvim_create_user_command('RiggedAssignDirect', function(args)
  require('rigged').assign(args.args, { mode = 'direct' })
end, { nargs = '?' })
vim.api.nvim_create_user_command('RiggedRebind', function(args)
  require('rigged').rebind(args.args, { line1 = args.line1, line2 = args.line2 })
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

vim.api.nvim_create_user_command('RiggedCommentSelection', function(args)
  require('rigged').comment(args.args, visual_range())
end, { nargs = '*', range = true })
vim.api.nvim_create_user_command('RiggedContextSelection', function()
  require('rigged').context(visual_range())
end, { range = true })
vim.api.nvim_create_user_command('RiggedAskSelection', function(args)
  require('rigged').ask(args.args, visual_range())
end, { nargs = '*', range = true })
