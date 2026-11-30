--- Indentation as Org does it, computed by the server: new lines get the
--- column `org-indent-line` gives them ('indentexpr', from the server's
--- on-type formatting), and `=` re-indents lines as `org-indent-region`
--- does (range formatting). `org_adapt_indentation` decides how far text goes.
---
--- Files with `org-indent-mode` (`org_startup_indented`, `#+STARTUP: indent`)
--- are shown indented without being changed: the server says how far each
--- line goes (`org-lsp/virtualIndent`), and the prefixes are inline virtual
--- text. Neovim does not repeat inline virtual text on the lines a long
--- line wraps into, so those go where `org-indent-mode`'s `wrap-prefix`
--- puts them through 'breakindent': `breakindentopt` `list:-1` starts them
--- as far as the match of 'formatlistpat' is wide, and the pattern knows
--- the long lines shown by their text, each with its column.
local M = {}

local namespace = vim.api.nvim_create_namespace('org_lsp_virtual_indent')

--- Per buffer shown indented: `wraps`, the prefix of each line that has
--- one and the column of the lines it wraps into, by row; `covered`, the
--- rows and the width the pattern was made for.
---@type table<integer, { wraps: table<integer, integer[]>, covered: { first: integer, last: integer, width: integer }? }>
local shown = {}

local SERVER = 'org_lsp'

---@param bufnr integer
---@return vim.lsp.Client?
local function client_for(bufnr)
  return vim.lsp.get_clients({ bufnr = bufnr, name = SERVER })[1]
end

--- 'indentexpr' of Org buffers: the column of line `v:lnum`, or -1 to
--- keep its indentation when the server does not answer in time.
---@return integer
function M.expr()
  local bufnr = vim.api.nvim_get_current_buf()
  local lnum = vim.v.lnum
  local client = client_for(bufnr)
  if not client then
    return -1
  end
  local params = {
    textDocument = vim.lsp.util.make_text_document_params(bufnr),
    position = { line = lnum - 1, character = 0 },
    ch = '\n',
    options = { tabSize = vim.bo[bufnr].tabstop, insertSpaces = true },
  }
  local response = client:request_sync('textDocument/onTypeFormatting', params, 500, bufnr)
  if not response or response.err then
    return -1
  end
  -- No edit: the line is indented as it should be.
  local edit = (response.result or {})[1]
  if not edit then
    return vim.fn.indent(lnum)
  end
  return vim.fn.strdisplaywidth(edit.newText)
end

--- The operator of `=`: `org-indent-region` over the lines moved over.
function M.operator()
  local bufnr = vim.api.nvim_get_current_buf()
  local first = vim.api.nvim_buf_get_mark(bufnr, '[')[1]
  local last = vim.api.nvim_buf_get_mark(bufnr, ']')[1]
  M.region(bufnr, first, last)
end

--- Re-indent lines `first` to `last` (1-based, inclusive).
---@param bufnr integer
---@param first integer
---@param last integer
function M.region(bufnr, first, last)
  local client = client_for(bufnr)
  if not client then
    return
  end
  local line_count = vim.api.nvim_buf_line_count(bufnr)
  local finish = last < line_count and { line = last, character = 0 }
    or { line = last - 1, character = #vim.api.nvim_buf_get_lines(bufnr, last - 1, last, false)[1] }
  local params = {
    textDocument = vim.lsp.util.make_text_document_params(bufnr),
    range = { start = { line = first - 1, character = 0 }, ['end'] = finish },
    options = { tabSize = vim.bo[bufnr].tabstop, insertSpaces = true },
  }
  local response = client:request_sync('textDocument/rangeFormatting', params, 2000, bufnr)
  if response and response.result and #response.result > 0 then
    vim.lsp.util.apply_text_edits(response.result, bufnr, client.offset_encoding)
  end
end

--- Show the prefixes the server sent for a document (`org-lsp/virtualIndent`):
--- `lines` of `[line, prefix, wrap, hidden stars]`, for its `version`.
---@param params { uri: string, version: integer, lines: integer[][] }
function M.virtual(params)
  local bufnr = require('org-lsp.buffers').of(params.uri)
  -- For older text than the buffer has: newer prefixes are on their way.
  if not bufnr or vim.lsp.util.buf_versions[bufnr] ~= params.version then
    return
  end
  -- An entry in a float (`K` in the agenda) is shown as it is: indented,
  -- its lines would be wider than the float made for them.
  if vim.b[bufnr].org_lsp_preview then
    return
  end
  vim.api.nvim_buf_clear_namespace(bufnr, namespace, 0, -1)
  for _, line in ipairs(params.lines) do
    local row, prefix, hidden = line[1], line[2], line[4]
    if prefix > 0 then
      pcall(vim.api.nvim_buf_set_extmark, bufnr, namespace, row, 0, {
        virt_text = { { (' '):rep(prefix) } },
        virt_text_pos = 'inline',
        right_gravity = false,
        undo_restore = false,
      })
    end
    -- Hidden stars keep their place: each shows as a space.
    for star = 0, hidden - 1 do
      pcall(vim.api.nvim_buf_set_extmark, bufnr, namespace, row, star, {
        end_col = star + 1,
        conceal = ' ',
        undo_restore = false,
      })
    end
  end
  -- A line that wraps goes on as `org-indent-mode`'s `wrap-prefix` has it:
  -- past the prefix, at its own indentation, a headline after its stars
  -- and a space, a list item a column after its bullet
  -- (`org-list-item-body-column`).
  if #params.lines == 0 then
    -- Shown as it is again: no line goes on past a prefix.
    if shown[bufnr] then
      shown[bufnr] = nil
      vim.bo[bufnr].formatlistpat = M.WRAP_PATTERN
    end
    return
  end
  local wraps = {}
  for _, line in ipairs(params.lines) do
    if line[2] > 0 then
      wraps[line[1]] = { line[2], line[3] }
    end
  end
  shown[bufnr] = { wraps = wraps }
  for _, win in ipairs(vim.fn.win_findbuf(bufnr)) do
    M.wrap_window(win)
  end
  M.wrap_lines(bufnr, true)
end

--- What the lines a long line wraps into line up with, past their own
--- indentation, for 'breakindentopt' `list:-1`: a headline's stars and a
--- space, a list item's bullet and a space.
M.WRAP_PATTERN = [[^\*\+ \|^\s*\%([-+]\|\s\*\|\d\+[.)]\)\s]]

--- At least this much of a line tells it from the others.
local KEY = 16

--- Window `win`, on a buffer shown indented, starts the lines a long line
--- wraps into as 'formatlistpat' says.
---@param win integer
function M.wrap_window(win)
  vim.wo[win][0].breakindent = true
  vim.wo[win][0].breakindentopt = 'list:-1'
end

---@param a string
---@param b string
---@return integer
local function common(a, b)
  local n = math.min(#a, #b)
  for i = 1, n do
    if a:byte(i) ~= b:byte(i) then
      return i - 1
    end
  end
  return n
end

--- How many characters of `text` are `columns` wide, or nil when it is
--- narrower or no characters end there.
---@param text string
---@param columns integer
---@return integer?
local function characters(text, columns)
  for count = 1, columns do
    local wide = vim.fn.strdisplaywidth(vim.fn.strcharpart(text, 0, count))
    if wide >= columns then
      return wide == columns and count or nil
    end
  end
end

--- Set 'formatlistpat' of `bufnr` so that the lines its windows show
--- wrapped, and those a screen above and below, go on at their
--- `wrap-prefix` column: the pattern holds the start of each of them, as
--- much as tells it from the other wrapped lines there that go on
--- elsewhere, and matches as many characters as its lines go on after.
--- Neovim compiles the pattern again for each line it draws, so it holds
--- those lines only, made again as the windows scroll past them. Unless
--- `force`, it is kept while it covers what shows.
---@param bufnr integer
---@param force boolean?
function M.wrap_lines(bufnr, force)
  local state = shown[bufnr]
  if not state or not vim.api.nvim_buf_is_loaded(bufnr) then
    return
  end
  -- The rows the windows show (0-based), and the narrowest of them.
  local top, bottom, height, width = math.huge, -1, 0, math.huge
  for _, win in ipairs(vim.fn.win_findbuf(bufnr)) do
    local info = vim.fn.getwininfo(win)[1]
    if info then
      top = math.min(top, info.topline - 1)
      bottom = math.max(bottom, info.botline - 1)
      height = math.max(height, info.height)
      width = math.min(width, info.width - info.textoff)
    end
  end
  if bottom < 0 then
    return
  end
  local covered = state.covered
  if not force and covered and covered.width == width and covered.first <= top and covered.last >= bottom then
    return
  end
  -- A screen more each way, for the windows to scroll into.
  local first, last = math.max(0, top - height), bottom + height
  state.covered = { first = first, last = last, width = width }
  local rows = vim.api.nvim_buf_get_lines(bufnr, first, last + 1, false)
  -- The lines that wrap, with how many characters the lines they wrap into
  -- go on after (-1: as the pattern without them says). Lines that do not
  -- wrap go on nowhere, and may match any start.
  local entries = {}
  for i, text in ipairs(rows) do
    local prefix, wrap = unpack(state.wraps[first + i - 1] or { 0, 0 })
    if prefix + vim.fn.strdisplaywidth(text) > width then
      table.insert(entries, { text = text, count = prefix > 0 and characters(text, wrap) or -1 })
    end
  end
  table.sort(entries, function(a, b)
    return a.text < b.text
  end)
  local next_common = {}
  for i = 1, #entries - 1 do
    next_common[i] = common(entries[i].text, entries[i + 1].text)
  end
  local keys = {}
  for i, entry in ipairs(entries) do
    if entry.count and entry.count > 0 then
      -- The most it shares with a line going on elsewhere, before or after.
      local shares = 0
      local run = math.huge
      for j = i - 1, 1, -1 do
        run = math.min(run, next_common[j])
        if entries[j].count ~= entry.count then
          shares = math.max(shares, run)
          break
        end
      end
      run = math.huge
      for j = i + 1, #entries do
        run = math.min(run, next_common[j - 1])
        if entries[j].count ~= entry.count then
          shares = math.max(shares, run)
          break
        end
      end
      local text = entry.text
      local length = math.min(#text, math.max(KEY, shares + 1))
      -- Not in the middle of a character.
      length = length + vim.str_utf_end(text, length)
      local key = text:sub(1, length):gsub('\\', '\\\\')
      if length >= #text then
        key = key .. '\\$'
      end
      keys[entry.count] = keys[entry.count] or {}
      keys[entry.count][key] = true
    end
  end
  local patterns = {}
  local counts = vim.tbl_keys(keys)
  table.sort(counts)
  for _, count in ipairs(counts) do
    local starts = vim.tbl_keys(keys[count])
    table.sort(starts)
    table.insert(patterns, ([[^\%%(\V%s\m\)\@=.\{%d}]]):format(table.concat(starts, [[\|]]), count))
  end
  table.insert(patterns, M.WRAP_PATTERN)
  local pattern = table.concat(patterns, [[\|]])
  if vim.bo[bufnr].formatlistpat ~= pattern then
    vim.bo[bufnr].formatlistpat = pattern
  end
end

local group = vim.api.nvim_create_augroup('org_lsp_virtual_indent', { clear = true })
vim.api.nvim_create_autocmd({ 'WinScrolled', 'WinResized' }, {
  group = group,
  -- Each buffer shown indented: its pattern is made again only when its
  -- windows went past what it covers.
  callback = function()
    for bufnr in pairs(shown) do
      M.wrap_lines(bufnr)
    end
  end,
})
vim.api.nvim_create_autocmd('BufWinEnter', {
  group = group,
  callback = function(args)
    if shown[args.buf] then
      M.wrap_window(vim.api.nvim_get_current_win())
      M.wrap_lines(args.buf)
    end
  end,
})
vim.api.nvim_create_autocmd('BufWipeout', {
  group = group,
  callback = function(args)
    shown[args.buf] = nil
  end,
})

--- Indent the Org buffer `bufnr` with the server.
---@param bufnr integer
function M.attach(bufnr)
  vim.bo[bufnr].indentexpr = "v:lua.require'org-lsp.indent'.expr()"
  -- Re-indent only lines that are opened (`o`, `O`, Enter) or asked for
  -- (CTRL-F), as Org does on RET and TAB, not as text is typed.
  vim.bo[bufnr].indentkeys = 'o,O,!^F'
  -- `gq` keeps wrapping text: the server's range formatting is
  -- indentation, which `=` does.
  if vim.bo[bufnr].formatexpr == 'v:lua.vim.lsp.formatexpr()' then
    vim.bo[bufnr].formatexpr = ''
  end
  local operator = "v:lua.require'org-lsp.indent'.operator"
  vim.keymap.set({ 'n', 'x' }, '=', function()
    vim.o.operatorfunc = operator
    return 'g@'
  end, { buffer = bufnr, expr = true, desc = 'Org: indent lines as org-indent-region' })
  vim.keymap.set('n', '==', function()
    vim.o.operatorfunc = operator
    return 'g@_'
  end, { buffer = bufnr, expr = true, desc = 'Org: indent the line as org-indent-region' })
end

return M
