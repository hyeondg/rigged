local uv = vim.uv or vim.loop
local Treesitter = {}
Treesitter.__index = Treesitter

local function read(path)
  local file = assert(io.open(path, 'rb'))
  local contents = file:read('*a')
  file:close()
  return contents
end

local function absolute(path, base)
  if path:match('^[/\\]') or path:match('^%a:[/\\]') then
    return vim.fs.normalize(path)
  end
  return vim.fs.normalize(base .. '/' .. path)
end

local function name_ok(name)
  return type(name) == 'string' and name:match('^[%w_%-]+$') ~= nil
end

-- Guard inheritance before asking Neovim to resolve its own runtime precedence
-- and extends rules. Missing required parents and cycles do not become partial
-- semantic queries; that automatic language entry is omitted with a diagnostic.
local function validate_inheritance(language, query, included, visiting, depth)
  assert(depth < 32, 'Query inheritance exceeds 32 levels')
  assert(not visiting[language], 'Cyclic query inheritance for ' .. language)
  visiting[language] = true
  local files = vim.api.nvim_get_runtime_file('queries/' .. language .. '/' .. query .. '.scm', true)
  for _, path in ipairs(files) do
    for line in (read(path) .. '\n'):gmatch('(.-)\n') do
      if line:sub(1, 1) ~= ';' then
        break
      end
      local parents = line:match('^;+%s*inherits%s*:?%s*(.-)%s*$')
      if parents then
        for parent in parents:gmatch('[^,%s]+') do
          local optional = parent:match('^%((.-)%)$')
          parent = optional or parent
          assert(name_ok(parent), 'Unsupported query inheritance name: ' .. parent)
          if parent ~= language and (not optional or not included) then
            local inherited = validate_inheritance(parent, query, true, visiting, depth + 1)
            assert(optional or #inherited > 0, 'Missing inherited query ' .. parent .. '/' .. query)
          end
        end
      end
    end
  end
  visiting[language] = nil
  return files
end

local function runtime_query(language)
  for _, query in ipairs({ 'teammates', 'tags' }) do
    if #vim.api.nvim_get_runtime_file('queries/' .. language .. '/' .. query .. '.scm', true) > 0 then
      validate_inheritance(language, query, false, {}, 0)
      local files = vim.treesitter.query.get_files(language, query)
      local chunks = {}
      for _, path in ipairs(files) do
        local header, lines = true, {}
        for line in (read(path) .. '\n'):gmatch('(.-)\n') do
          if line:sub(1, 1) ~= ';' then
            header = false
          end
          if not (header and (line:match('^;+%s*inherits%s*:?%s*') or line:match('^;+%s*extends%s*$'))) then
            lines[#lines + 1] = line
          end
        end
        chunks[#chunks + 1] = table.concat(lines, '\n')
      end
      return table.concat(chunks, '\n'), files
    end
  end
end

function Treesitter.new(opts)
  local configuration = opts.config
  local self = setmetatable({
    enabled = configuration ~= false,
    root = opts.root,
    request = opts.request,
    message = opts.message or function() end,
    diagnostics = {},
    bindings = {},
    documents = {},
    languages = {},
    mapping_revision = 0,
    custom_command = opts.custom_command,
  }, Treesitter)
  if not self.enabled then
    return self
  end
  if configuration == nil or configuration == true then
    configuration = {}
  end
  assert(type(configuration) == 'table', 'treesitter must be false, true, or an options table')
  if configuration.config then
    self.config_path = absolute(configuration.config, self.root)
    local ok, manifest = pcall(function()
      return vim.json.decode(read(self.config_path))
    end)
    if ok and type(manifest) == 'table' then
      self.documents = manifest.documents or {}
      for _, language in ipairs(manifest.languages or {}) do
        self.languages[language.name] = language
      end
    else
      self.diagnostics[#self.diagnostics + 1] = 'Cannot inspect explicit Tree-sitter manifest: ' .. tostring(manifest)
    end
    return self
  end
  local discovered = {}
  for _, path in ipairs(vim.api.nvim_get_runtime_file('parser/*', true)) do
    local filename = vim.fn.fnamemodify(path, ':t')
    local name, extension = filename:match('^(.-)%.([^.]+)$')
    if name_ok(name) and (extension == 'so' or extension == 'dylib' or extension == 'dll') and not discovered[name] then
      discovered[name] = { name = name, parser = uv.fs_realpath(path) or path }
    end
  end
  for _, override in ipairs(configuration.languages or {}) do
    assert(type(override) == 'table' and name_ok(override.name), 'Each treesitter.languages entry requires a valid name')
    local language = vim.tbl_extend('force', discovered[override.name] or {}, override)
    assert(type(language.parser) == 'string', 'A native parser path is required for ' .. override.name)
    language.parser = absolute(language.parser, self.root)
    if language.query_path then
      language.query_path = absolute(language.query_path, self.root)
    end
    discovered[override.name] = language
  end
  self.documents = vim.deepcopy(configuration.documents or {})
  local manifest = { schema_version = 1, languages = {}, documents = next(self.documents) and self.documents or vim.empty_dict() }
  local names = vim.tbl_keys(discovered)
  table.sort(names)
  for _, name in ipairs(names) do
    local language = discovered[name]
    local valid = true
    if language.query == nil and language.query_path == nil then
      local ok, query, sources = pcall(runtime_query, name)
      if ok then
        language.query = query
        language._query_sources = sources
      else
        valid = false
        self.diagnostics[#self.diagnostics + 1] = name .. ': ' .. tostring(query)
      end
    end
    self.languages[name] = vim.deepcopy(language)
    if valid then
      language._query_sources = nil
      manifest.languages[#manifest.languages + 1] = language
    end
  end
  self.manifest = manifest
  if not opts.custom_command then
    local encoded = vim.json.encode(manifest)
    local directory = vim.fn.fnamemodify(opts.db, ':h')
    vim.fn.mkdir(directory, 'p')
    self.config_path = directory .. '/teammates-treesitter-' .. vim.fn.sha256(encoded):sub(1, 24) .. '.json'
    local temporary = self.config_path .. '.' .. tostring(uv.hrtime()) .. '.tmp'
    local file = assert(uv.fs_open(temporary, 'w', 384))
    assert(uv.fs_write(file, encoded, 0) == #encoded, 'Incomplete Tree-sitter manifest write')
    assert(uv.fs_fsync(file))
    assert(uv.fs_close(file))
    assert(uv.fs_rename(temporary, self.config_path))
  end
  return self
end

function Treesitter:language(path, buf)
  if not self.enabled then
    return nil
  end
  local explicit = self.documents[path]
  if type(explicit) == 'string' then
    return explicit
  end
  local basename = vim.fn.fnamemodify(path, ':t')
  for _, field in ipairs({ 'filenames', 'extensions' }) do
    local found
    for name, configured in pairs(self.languages) do
      for _, pattern in ipairs(configured[field] or {}) do
        local suffix = '.' .. pattern:gsub('^%.+', '')
        local matches = field == 'filenames' and pattern == basename or (field == 'extensions' and basename:sub(-#suffix) == suffix)
        if matches then
          if found and found ~= name then
            return nil
          end -- Let the core report an ambiguous path route.
          found = name
        end
      end
    end
    if found then
      return found
    end
  end
  local filename = absolute(path, self.root)
  if not buf then
    for _, candidate in ipairs(vim.api.nvim_list_bufs()) do
      if vim.api.nvim_buf_is_loaded(candidate) and vim.fs.normalize(vim.api.nvim_buf_get_name(candidate)) == filename then
        buf = candidate
        break
      end
    end
  end
  local filetype = buf and vim.api.nvim_buf_is_valid(buf) and vim.bo[buf].filetype or ''
  if filetype == '' then
    local ok, matched = pcall(vim.filetype.match, { filename = filename, buf = buf })
    if ok then
      filetype = matched or ''
    end
  end
  if filetype == '' then
    return nil
  end
  return vim.treesitter.language.get_lang(filetype) or filetype:match('^[^.]+')
end

function Treesitter:bind(document, buf, callback)
  callback = callback or function() end
  if self.closed then
    return
  end
  if not self.enabled then
    callback()
    return
  end
  local id = document.document_id
  local desired = self:language(document.path, buf) or false
  local binding = self.bindings[id]
  if not binding then
    binding = { callbacks = {}, path = document.path }
    self.bindings[id] = binding
  end
  binding.desired = desired
  if not binding.pending and binding.language == desired then
    callback()
    return
  end
  binding.callbacks[#binding.callbacks + 1] = callback
  if binding.pending then
    return
  end
  local function send()
    binding.pending = true
    local language = binding.desired
    self.request('semantic.bind', { document_id = id, language = language or vim.NIL }, function(err, result)
      if self.closed then
        return
      end
      binding.pending = false
      binding.language = language
      binding.index_status = err and 'unavailable' or result.index_status
      binding.diagnostic = err and (err.message or err.code) or result.diagnostic
      binding.extraction_mode = not err and result.extraction_mode or nil
      if type(binding.diagnostic) ~= 'string' and binding.index_status ~= 'ready' then
        binding.diagnostic = 'Semantic indexing is '
          .. tostring(binding.index_status or 'unavailable')
          .. (language and (' for parser ' .. language) or '; no language was selected')
      end
      if type(binding.diagnostic) == 'string' and binding.reported ~= binding.diagnostic then
        binding.reported = binding.diagnostic
        self.message('Semantic indexing · ' .. document.path, binding.diagnostic .. '\nPositional editing and comments remain available.')
      end
      if binding.desired ~= language then
        send()
        return
      end
      local callbacks = binding.callbacks
      binding.callbacks = {}
      for _, done in ipairs(callbacks) do
        done()
      end
    end)
  end
  send()
end

function Treesitter:bind_all(callback)
  callback = callback or function() end
  if self.closed then
    return
  end
  if not self.enabled then
    callback()
    return
  end
  if self.sweep then
    self.sweep[#self.sweep + 1] = callback
    return
  end
  self.sweep = { callback }
  local revision = self.mapping_revision
  local function finish()
    if self.closed then
      return
    end
    if revision ~= self.mapping_revision then
      local callbacks = self.sweep or {}
      self.sweep = nil
      self:bind_all(function()
        for _, done in ipairs(callbacks) do
          done()
        end
      end)
      return
    end
    local callbacks = self.sweep or {}
    self.sweep = nil
    for _, done in ipairs(callbacks) do
      done()
    end
  end
  self.request('document.list', {}, function(err, result)
    if self.closed then
      return
    end
    if err then
      finish()
      return
    end
    local remaining = #(result.documents or {})
    if remaining == 0 then
      finish()
      return
    end
    for _, document in ipairs(result.documents) do
      self:bind(document, nil, function()
        remaining = remaining - 1
        if remaining == 0 then
          finish()
        end
      end)
    end
  end)
end

function Treesitter:connected()
  self.mapping_revision = self.mapping_revision + 1
  for _, binding in pairs(self.bindings) do
    if not binding.pending then
      binding.language = nil
    end
  end
  for _, message in ipairs(self.diagnostics) do
    self.message('Tree-sitter configuration', message)
  end
end

function Treesitter:filetype_changed(buf)
  local filename = vim.fs.normalize(vim.api.nvim_buf_get_name(buf))
  for _, binding in pairs(self.bindings) do
    if absolute(binding.path, self.root) == filename then
      self.mapping_revision = self.mapping_revision + 1
      binding.desired = self:language(binding.path, buf) or false
      if not binding.pending then
        binding.language = nil
      end
    end
  end
end

function Treesitter:status()
  local bindings = {}
  for id, binding in pairs(self.bindings) do
    bindings[id] =
      { language = binding.language or nil, index_status = binding.index_status, diagnostic = binding.diagnostic, extraction_mode = binding.extraction_mode }
  end
  return {
    enabled = self.enabled,
    config = self.config_path,
    custom_command = self.custom_command or false,
    diagnostics = vim.deepcopy(self.diagnostics),
    bindings = bindings,
    languages = vim.deepcopy(self.languages),
  }
end

function Treesitter:close()
  self.closed = true
  self.sweep = nil
  for _, binding in pairs(self.bindings) do
    binding.callbacks = {}
  end
end

return Treesitter
