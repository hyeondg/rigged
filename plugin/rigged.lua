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
action('RiggedAsk', 'ask', { nargs = '*' })
action('RiggedSessions', 'sessions')
action('RiggedResume', 'resume', { nargs = 1 })
action('RiggedReview', 'review', { nargs = '?' })
action('RiggedApply', 'apply', { nargs = '?' })
action('RiggedReject', 'reject', { nargs = '?' })
action('RiggedCancel', 'cancel')
action('RiggedSearch', 'search', { nargs = '*' })
