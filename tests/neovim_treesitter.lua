-- nvim --headless -u NONE -l tests/neovim_treesitter.lua
-- TEAMMATES_BIN enables real native parser loading and shared-annotation checks.
vim.opt.runtimepath:prepend(vim.fn.getcwd())
vim.cmd('runtime plugin/teammates.lua')
local Treesitter = require('teammates.treesitter')
local Workspace = require('teammates.workspace')
local uv = vim.uv or vim.loop
local fixture = vim.fn.tempname()
vim.fn.mkdir(fixture, 'p')
local runtime = fixture .. '/runtime'
local project = fixture .. '/project'
vim.fn.mkdir(project, 'p')
vim.opt.runtimepath:prepend(runtime)
local checks = 0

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
local function write(path, value)
  vim.fn.mkdir(vim.fn.fnamemodify(path, ':h'), 'p')
  vim.fn.writefile(vim.split(value, '\n', { plain = true }), path, 'b')
end
local function read(path)
  return table.concat(vim.fn.readfile(path, 'b'), '\n')
end
local function parser(name)
  for _, path in ipairs(vim.api.nvim_get_runtime_file('parser/*', true)) do
    if vim.fn.fnamemodify(path, ':t'):match('^' .. name .. '%.') then
      return path
    end
  end
  error('Test requires Neovim bundled parser ' .. name)
end
local c_query =
  '(function_definition declarator: (function_declarator declarator: (identifier) @name) body: (compound_statement) @body) @definition.custom_function'
local lua_query = '(function_declaration name: (identifier) @name body: (block) @body) @definition.function'
write(runtime .. '/queries/c/teammates.scm', '; inherits: teammates_fixture_base\n; A local query header.\n')
write(runtime .. '/queries/teammates_fixture_base/teammates.scm', c_query .. '\n')
write(runtime .. '/queries/c/tags.scm', 'this tags query must not be selected\n')
write(runtime .. '/queries/lua/tags.scm', lua_query .. '\n')
vim.treesitter.language.register('lua', 'teammates_fixture_alias')
local custom_query = fixture .. '/custom-query.scm'
write(custom_query, lua_query)
local options = {
  languages = {
    {
      name = 'custom_native',
      parser = parser('lua'),
      symbol = 'tree_sitter_lua',
      query_path = custom_query,
      extensions = { 'customext', '..custom.ext' },
      filenames = { 'TeammatesBuildfile' },
    },
    { name = 'missing_native', parser = fixture .. '/absent.so', extensions = { 'missingparser' } },
  },
  documents = { ['generated.inc'] = 'c' },
}

local function unit()
  local ts = Treesitter.new({ root = project, db = fixture .. '/state.sqlite3', config = options, request = function() end })
  local manifest = vim.json.decode(read(ts.config_path))
  same(manifest.schema_version, 1, 'generated manifest uses the versioned native parser schema')
  local entries = {}
  for _, entry in ipairs(manifest.languages) do
    entries[entry.name] = entry
  end
  check(entries.c and entries.lua, 'runtime discovery includes bundled C and Lua parsers outside share/nvim/runtime')
  same(entries.c.parser, parser('c'), 'native parser runtime precedence is preserved')
  check(entries.c.query:find('@definition.custom_function', 1, true), 'inherited teammates query is flattened into startup configuration')
  check(not entries.c.query:find('inherits:', 1, true), 'resolved query inheritance modelines are stripped')
  check(not entries.c.query:find('must not be selected', 1, true), 'teammates.scm takes precedence over tags.scm')
  check(entries.lua.query:find('@definition.function', 1, true), 'tags.scm supplies extraction when teammates.scm is absent')
  same(entries.custom_native.query_path, custom_query, 'an explicit query file is preserved for the native loader')
  same(ts:language('generated.inc'), 'c', 'explicit document mapping overrides inferred filetype')
  same(ts:language('anything.customext'), 'custom_native', 'configured extensions override inferred routing')
  same(ts:language('generated.custom.ext'), 'custom_native', 'compound extension routes normalize leading dots and match the complete suffix')
  same(ts:language('TeammatesBuildfile'), 'custom_native', 'configured filename routing is retained')
  local buf = vim.api.nvim_create_buf(true, false)
  vim.api.nvim_buf_set_name(buf, project .. '/NoExtension')
  vim.bo[buf].filetype = 'teammates_fixture_alias'
  same(ts:language('NoExtension', buf), 'lua', 'language.register aliases select an extensionless buffer parser')
  same(ts:language('unopened.lua'), 'lua', 'Neovim filetype detection maps unopened registered documents')
  local explicit = Treesitter.new({ root = project, db = fixture .. '/explicit.sqlite3', config = { config = ts.config_path }, request = function() end })
  same(explicit:language('generated.inc', buf), 'c', 'explicit manifest document mappings precede the buffer filetype')
  local disabled = Treesitter.new({
    root = project,
    db = fixture .. '/off.sqlite3',
    config = false,
    request = function()
      error('disabled')
    end,
  })
  disabled:bind_all(function() end)
  check(not disabled.enabled and not disabled.config_path, 'treesitter=false disables manifest and binding work')
  local custom = Treesitter.new({ root = project, db = fixture .. '/custom.sqlite3', config = options, custom_command = true, request = function() end })
  check(custom.config_path == nil, 'automatic startup configuration is not injected into custom commands')
  local teammates = require('teammates')
  local command = { 'explicit-service', '--user-argument' }
  teammates.setup({ root = project, db = fixture .. '/custom-command.sqlite3', cmd = command, treesitter = options })
  same(command, { 'explicit-service', '--user-argument' }, 'setup does not mutate the explicit sidecar command')
  teammates.stop()

  local messages, calls = {}, 0
  local fake
  fake = Treesitter.new({
    root = project,
    db = fixture .. '/fake.sqlite3',
    config = options,
    message = function(_, message)
      messages[#messages + 1] = message
    end,
    request = function(method, params, callback)
      if method == 'document.list' then
        callback(nil, { documents = { { document_id = 'fixture', path = 'document.missingparser' } } })
      else
        same(method, 'semantic.bind', 'only parser names are sent over the binding protocol')
        check(params.parser == nil and params.query == nil, 'binding requests contain no executable paths or source loading instruction')
        calls = calls + 1
        callback(nil, { index_status = 'parser_unavailable', diagnostic = 'Native parser could not be opened' })
      end
    end,
  })
  fake:bind_all()
  fake:bind_all()
  same(calls, 1, 'unchanged document bindings are cached')
  same(#messages, 1, 'unavailable parser diagnostic is shown once')
  fake:connected()
  fake:bind_all()
  same(calls, 2, 'reconnection replays process-local language bindings')
  same(#messages, 1, 'reconnection does not repeat the same parser diagnostic')

  local held, completed, bound = nil, false, {}
  local racing = Treesitter.new({
    root = project,
    db = fixture .. '/race.sqlite3',
    config = options,
    custom_command = true,
    request = function(method, params, callback)
      if method == 'document.list' then
        callback(
          nil,
          { documents = {
            { document_id = 'first', path = 'NoExtension' },
            { document_id = 'last', path = 'other.lua' },
          } }
        )
      else
        bound[params.document_id] = params.language
        if params.document_id == 'last' and not held then
          held = callback
        else
          callback(nil, { index_status = 'ready' })
        end
      end
    end,
  })
  racing:bind_all(function()
    completed = true
  end)
  check(held and not completed, 'the last binding can delay a sweep after an earlier document finished')
  vim.bo[buf].filetype = 'c'
  racing:filetype_changed(buf)
  racing:bind_all(function()
    same(bound.first, 'c', 'coalesced callbacks observe the latest filetype mapping')
  end)
  held(nil, { index_status = 'ready' })
  check(completed, 'an invalidated sweep is completed after its fresh binding pass')
  vim.bo[buf].filetype = 'teammates_fixture_alias'

  write(runtime .. '/queries/teammates_fixture_base/teammates.scm', '; inherits: c\n' .. c_query)
  local cyclic = Treesitter.new({ root = project, db = fixture .. '/cycle.sqlite3', request = function() end })
  check(#cyclic.diagnostics > 0, 'cyclic runtime query inheritance produces a diagnostic')
  local c_loaded = false
  for _, entry in ipairs(cyclic.manifest.languages) do
    if entry.name == 'c' then
      c_loaded = true
    end
  end
  check(not c_loaded, 'an unresolved inherited query never becomes a partial extraction query')
  write(runtime .. '/queries/teammates_fixture_base/teammates.scm', c_query .. '\n')
  vim.api.nvim_buf_delete(buf, { force = true })
end

local function integration()
  local binary = vim.env.TEAMMATES_BIN
  if not binary or binary == '' then
    return
  end
  local teammates = require('teammates')
  local database = fixture .. '/service.sqlite3'
  local function configure()
    teammates.setup({ root = project, db = database, binary = binary, treesitter = options })
  end
  local function rpc(method, params)
    local done, failure, value
    teammates.request(method, params or {}, function(err, result)
      failure, value, done = err, result, true
    end)
    await(function()
      return done
    end, method .. ' completes')
    assert(not failure, method .. ': ' .. vim.inspect(failure))
    return value
  end
  local function symbols(id)
    return rpc('semantic.symbols', { document_id = id }).documents[1]
  end
  write(project .. '/example.c', 'int twice(int x) { return x * 2; }\n')
  vim.cmd('edit! ' .. vim.fn.fnameescape(project .. '/example.c'))
  local c_buf = vim.api.nvim_get_current_buf()
  vim.bo[c_buf].filetype = 'c'
  configure()
  teammates.attach()
  local attached
  teammates.flush(function(err, entry)
    assert(not err, vim.inspect(err))
    attached = entry.document_id
  end, c_buf)
  await(function()
    return attached ~= nil
  end, 'attachment waits for its language binding')
  local c = symbols(attached)
  same(c.language, 'c', 'native C grammar is loaded through the generated manifest')
  same(c.index_status, 'ready', 'C semantic extraction is available')
  same(c.extraction_mode, 'tags_query', 'custom runtime extraction query is active')
  check(#c.occurrences > 0 and c.occurrences[1].kind == 'custom_function', 'custom query capture determines the occurrence kind')
  local lua = rpc('document.open', { op_id = Workspace.operation_id(), path = 'unopened.lua', text = 'local function twice(x) return x * 2 end\n' })
  await(function()
    local binding = teammates.status().treesitter.bindings[lua.document_id]
    return binding and binding.index_status == 'ready'
  end, 'document registered outside the editor is bound through filetype detection')
  same(symbols(lua.document_id).language, 'lua', 'an unopened Lua document receives its available native parser')
  local routed = rpc('document.open', { op_id = Workspace.operation_id(), path = 'helper.customext', text = 'function custom_name() return 1 end\n' })
  await(function()
    local binding = teammates.status().treesitter.bindings[routed.document_id]
    return binding and binding.index_status == 'ready'
  end, 'configured extension routes a custom native parser name')
  same(symbols(routed.document_id).language, 'custom_native', 'a custom parser name and symbol load without a language table')

  write(project .. '/ScriptWithoutExtension', 'local function instant(x) return x end\n')
  vim.cmd('edit! ' .. vim.fn.fnameescape(project .. '/ScriptWithoutExtension'))
  local alias_buf = vim.api.nvim_get_current_buf()
  vim.bo[alias_buf].filetype = 'teammates_fixture_alias'
  teammates.attach()
  teammates.comment('Capture semantics immediately', { line1 = 1, line2 = 1 })
  await(function()
    return teammates.status().workspace.last_annotation ~= nil
  end, 'immediate comment after attaching an alias buffer completes')
  local annotation_id = teammates.status().workspace.last_annotation
  local annotation = rpc('annotation.read', { annotation_id = annotation_id })
  check(type(annotation.semantic) == 'table', 'the first alias-buffer comment captures a semantic selector before binding races')
  same(annotation.semantic.owner.language, 'lua', 'captured selector uses the filetype registration')
  vim.bo[alias_buf].filetype = 'c'
  local alias_document = teammates.status().workspace.documents[alias_buf].document_id
  await(function()
    local binding = teammates.status().treesitter.bindings[alias_document]
    return binding and binding.language == 'c'
  end, 'FileType changes update the process-local parser selection')
  vim.bo[alias_buf].filetype = 'teammates_fixture_alias'

  write(project .. '/unsupported.missingparser', 'text remains editable\n')
  vim.cmd('edit! ' .. vim.fn.fnameescape(project .. '/unsupported.missingparser'))
  local unsupported = vim.api.nvim_get_current_buf()
  teammates.attach()
  local previous = teammates.status().workspace.last_annotation
  teammates.comment('Positional comment still works', { line1 = 1, line2 = 1 })
  await(function()
    return teammates.status().workspace.last_annotation ~= previous
  end, 'missing native parser does not block positional comments')
  local unsupported_id = teammates.status().workspace.documents[unsupported].document_id
  same(symbols(unsupported_id).index_status, 'parser_unavailable', 'missing native parser is reported explicitly')
  local pid = teammates.status().sidecar_pid
  teammates.stop()
  await(function()
    return not uv.kill(pid, 0)
  end, 'the parser-enabled sidecar stops')
  vim.api.nvim_set_current_buf(alias_buf)
  configure()
  teammates.attach()
  local rebound
  teammates.flush(function(err)
    assert(not err, vim.inspect(err))
    rebound = true
  end, alias_buf)
  await(function()
    return rebound
  end, 'restart restores language bindings before annotation access')
  same(symbols(alias_document).language, 'lua', 'an extensionless registered buffer is rebound after process restart')
  same(rpc('annotation.read', { annotation_id = annotation_id }).semantic.owner.language, 'lua', 'durable selector evidence survives parser-enabled restart')
  teammates.stop()
end

local ok, failure = xpcall(function()
  unit()
  integration()
end, debug.traceback)
if package.loaded.teammates then
  require('teammates').stop()
end
if ok then
  vim.fn.delete(fixture, 'rf')
  print(('Teammates runtime Tree-sitter checks passed: %d'):format(checks))
  vim.cmd('qa!')
else
  io.stderr:write(failure .. '\nFixtures retained at ' .. fixture .. '\n')
  vim.cmd('cquit 1')
end
