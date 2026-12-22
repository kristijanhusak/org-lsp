-- End-to-end test of the Neovim shim against the real server.
--
--   cargo build -p org-lsp && nvim --headless -u NONE -l tests/nvim/e2e.lua
--
-- Exits non-zero on the first failed check.

local root = vim.fs.dirname(vim.fs.dirname(vim.fs.dirname(vim.fs.abspath(debug.getinfo(1, 'S').source:sub(2)))))
local server = os.getenv('ORG_LSP_BIN') or vim.fs.joinpath(root, 'target', 'debug', 'org-lsp')

local checks = 0
local function check(condition, message)
  checks = checks + 1
  if not condition then
    io.stderr:write(('FAIL: %s\n'):format(message))
    vim.cmd('cquit 1')
  end
end

local function eq(actual, expected, message)
  check(vim.deep_equal(actual, expected), ('%s\n  expected: %s\n  actual:   %s'):format(message, vim.inspect(expected), vim.inspect(actual)))
end

--- Wait until `predicate` holds; fail the test if it never does.
local function wait(message, predicate)
  check(vim.wait(15000, predicate, 10), 'timed out waiting for ' .. message)
end

--- Type keys in normal mode, with mappings applied.
local function press(keys)
  vim.api.nvim_feedkeys(vim.keycode(keys), 'mx', false)
end

--- A headline with its tags where `org-todo` puts them: ending at column 77.
local function tagged(headline, tags)
  return headline .. (' '):rep(77 - vim.fn.strdisplaywidth(headline) - #tags) .. tags
end

local function line(number)
  return vim.api.nvim_buf_get_lines(0, number - 1, number, false)[1]
end

-- Load the plugin the way a plugin manager would: the repo root on the
-- runtime path, then its plugin/ file.
-- The directory of org-roam's notes.
local roam_dir = vim.fn.tempname()
local journal_dir = vim.fn.tempname()
vim.g.org_lsp = {
  cmd = { server },
  settings = {
    org_todo_keyword_faces = { TODO = ':foreground #ff8800 :weight bold' },
    org_tag_faces = { tag = '#0088ff' },
    org_roam_enabled = true,
    org_roam_directory = roam_dir,
    org_journal_enabled = true,
    org_journal_dir = journal_dir,
    -- Two looks of levels, the deeper ones in the second, and headlines
    -- highlighted to the edge of the window.
    org_n_level_faces = 2,
    org_cycle_level_faces = false,
    org_fontify_whole_heading_line = true,
    org_custom_properties = { 'ID' },
    -- Shift and the arrows are Org's wherever they apply, as in Emacs.
    org_support_shift_select = false,
  },
}
vim.opt.runtimepath:prepend(root)
local uri_lib = require('org-lsp.uri')
vim.cmd('filetype plugin on')
vim.cmd('syntax on')
vim.cmd('runtime plugin/org-lsp.lua')

local file = vim.fn.tempname() .. '.org'
vim.fn.writefile(vim.fn.readfile(vim.fs.joinpath(root, 'tests', 'nvim', 'sample.org')), file)
vim.cmd.edit(file)
local bufnr = vim.api.nvim_get_current_buf()
eq(vim.bo.filetype, 'org', 'filetype is detected')

-- 1. The server attaches without any configuration beyond the binary path.
local client
wait('the server to attach', function()
  client = vim.lsp.get_clients({ bufnr = bufnr, name = 'org_lsp' })[1]
  return client ~= nil and client.initialized
end)
eq(client.server_info.name, 'org-lsp', 'server identifies itself')
eq(client.offset_encoding, 'utf-8', 'UTF-8 positions are negotiated')

-- 2. Semantic tokens arrive and carry the expected types and modifiers.
local function token_at(row, col)
  local tokens = vim.lsp.semantic_tokens.get_at_pos(bufnr, row, col)
  return tokens and tokens[1]
end
wait('semantic tokens', function()
  return token_at(1, 0) ~= nil
end)
eq(token_at(0, 0).type, 'keyword', '#+TITLE: is a keyword token')
eq(token_at(1, 0).type, 'stars', 'headline stars')
check(token_at(1, 0).modifiers.level1, 'stars carry the level modifier')
eq(token_at(1, 2).type, 'todoKeyword', 'TODO keyword')
eq(token_at(1, 7).type, 'headline', 'headline title')
check(token_at(1, 14).modifiers.bold and token_at(1, 14).modifiers.level1, 'bold inside a title keeps both modifiers')
eq(token_at(1, 20).type, 'tag', 'tags')
eq(token_at(2, 19).type, 'link', 'link')
eq(token_at(4, 0).modifiers.level2, true, 'second-level stars')
check(token_at(2, 3) == nil, 'plain text has no token')
-- Columns after multi-byte characters land on the right text.
eq(token_at(9, 2).type, 'headline', 'title after wide characters')

-- 3. Token groups are linked to real highlight groups.
eq(vim.api.nvim_get_hl(0, { name = '@lsp.typemod.headline.level1.org' }).link, 'Title', 'level 1 links to Title')
eq(vim.api.nvim_get_hl(0, { name = '@lsp.mod.bold.org' }).link, '@markup.strong', 'bold links to @markup.strong')
-- A group nvim-orgmode themes define takes precedence once it exists.
vim.api.nvim_set_hl(0, '@org.headline.level2', { fg = '#123456' })
vim.cmd('hi clear @lsp.typemod.headline.level2.org')
vim.api.nvim_exec_autocmds('ColorScheme', {})
eq(vim.api.nvim_get_hl(0, { name = '@lsp.typemod.headline.level2.org' }).link, '@org.headline.level2', 'prefers @org.* groups')
-- A keyword with a face of its own (`org_todo_keyword_faces`) shows in it.
local todo_face = vim.api.nvim_get_hl(0, { name = 'OrgLspTodoFace_TODO' })
eq({ todo_face.fg, todo_face.bold }, { 0xff8800, true }, 'the face of TODO')
wait('the face on the TODO keyword', function()
  local marks = vim.api.nvim_buf_get_extmarks(bufnr, -1, { 1, 2 }, { 1, 2 }, { details = true, overlap = true })
  for _, mark in ipairs(marks) do
    if mark[4].hl_group == 'OrgLspTodoFace_TODO' then
      return true
    end
  end
  return false
end)
-- A tag with a face of its own (`org_tag_faces`): its name, not the colons.
wait('the face on the tag', function()
  local marks = vim.api.nvim_buf_get_extmarks(bufnr, -1, { 1, 0 }, { 1, -1 }, { details = true })
  for _, mark in ipairs(marks) do
    if mark[4].hl_group == 'OrgLspTagFace_tag' then
      return mark[3] == 21 and mark[4].end_col == 24
    end
  end
  return false
end)
eq(vim.api.nvim_get_hl(0, { name = 'OrgLspTagFace_tag' }).fg, 0x0088ff, 'the face of the tag')
-- The plugin's syntax stays under the server's colors (`replace_syntax`
-- off), in the groups its tokens show.
eq(vim.bo.syntax, 'org', 'the syntax for Org stays')
eq(vim.fn.synIDattr(vim.fn.synIDtrans(vim.fn.synID(2, 1, 1)), 'name'),
  vim.fn.synIDattr(vim.fn.synIDtrans(vim.fn.hlID('@lsp.typemod.stars.level1.org')), 'name'),
  'the stars in the syntax as in the server\'s colors')

-- 4. Folding comes from the server; the file opens unfolded.
eq(vim.wo.foldmethod, 'expr', 'foldmethod')
wait('folds', function()
  return vim.fn.foldlevel(3) > 0
end)
eq(vim.fn.foldclosed(2), -1, 'file starts with everything visible')
vim.api.nvim_win_set_cursor(0, { 2, 0 })
press('<Tab>')
eq({ vim.fn.foldclosed(2), vim.fn.foldclosedend(2) }, { 2, 7 }, 'TAB folds the subtree')
-- The closed fold shows its headline as it shows open, then
-- `org-ellipsis` (`...`), as Emacs shows a folded heading.
local folded = vim.api.nvim_win_call(0, function()
  vim.v.foldstart = 2
  return require('org-lsp.folds').foldtext()
end)
eq(folded[#folded], { '...', 'OrgLspEllipsis' }, 'the ellipsis after the headline')
local shown = vim.iter(folded):map(function(chunk)
  return chunk[1]
end):join('')
eq(shown, '* TODO First *bold* :tag:...', 'the headline as it shows open')
check(vim.tbl_contains(folded[1][2], '@lsp.typemod.stars.level1.org'), 'the stars in the color of their level')
eq(vim.wo.foldtext, "v:lua.require'org-lsp.folds'.foldtext()", 'foldtext')
press('<Tab>')
eq(vim.fn.foldclosed(2), -1, 'TAB again opens it')
eq({ vim.fn.foldclosed(5), vim.fn.foldclosedend(5) }, { 5, 7 }, '...with the child still folded')
press('<Tab>')
eq(vim.fn.foldclosed(5), -1, 'third TAB shows everything')
-- A single blank line before the next headline folds with the subtree,
-- as in Emacs (`org-cycle-separator-lines`).
vim.api.nvim_win_set_cursor(0, { 8, 0 })
press('<Tab>')
eq({ vim.fn.foldclosed(8), vim.fn.foldclosedend(8) }, { 8, 9 }, 'the blank line is folded into the subtree')
press('<Tab>')
eq(vim.fn.foldclosed(8), -1, 'and shown again')
press('<S-Tab>')
eq(vim.fn.foldclosed(2), 2, 'S-TAB folds the whole file')
press('<S-Tab>')
eq(vim.fn.foldclosed(2), -1, 'S-TAB again unfolds it')
-- A file opens as its `#+STARTUP:` says: with `content` the headlines
-- show, those without children folded, and drawers folded; the plugin's
-- `startup_folded` gives way to it.
require('org-lsp').config.startup_folded = 'overview'
local startup = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '#+STARTUP: content', '* A', ':PROPERTIES:', ':ID: 1', ':END:', 'text', '** B', 'b text', '* C', 'c text' }, startup)
vim.cmd.edit(startup)
wait('the folds it opens with', function()
  return vim.fn.foldclosed(10) == 9
end)
eq({ vim.fn.foldclosed(3), vim.fn.foldclosed(6), vim.fn.foldclosed(8) }, { 3, -1, 7 }, 'startup folds: drawer and childless headlines')
-- A headline folded before it ever showed open keeps its colors. Neovim
-- then marks only the first token of a closed fold's first line
-- (`check_fold` in its semantic_tokens.lua), which depends on when the
-- tokens come; the state it leaves is made here by hand: the stars marked,
-- the rest not.
local never_open = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '* TODO Folded first', 'text', '* Other', 'more' }, never_open)
vim.cmd.edit(never_open)
local never_open_buf = vim.api.nvim_get_current_buf()
wait('its tokens drawn', function()
  local tokens = vim.lsp.semantic_tokens.get_at_pos(never_open_buf, 0, 7) or {}
  return #tokens > 0 and tokens[1].marked
end)
vim.cmd('normal! zM')
check(vim.fn.foldclosed(1) == 1, 'the headline folded')
for col = 2, 18 do
  for _, token in ipairs(vim.lsp.semantic_tokens.get_at_pos(never_open_buf, 0, col) or {}) do
    token.marked = false
    local namespace = vim.api.nvim_create_namespace('nvim.lsp.semantic_tokens:' .. token.client_id)
    for _, found in ipairs(vim.api.nvim_buf_get_extmarks(never_open_buf, namespace, { 0, token.start_col }, { 0, token.start_col }, {})) do
      vim.api.nvim_buf_del_extmark(never_open_buf, namespace, found[1])
    end
  end
end
-- Neovim tells of the stars it marked.
local stars = vim.lsp.semantic_tokens.get_at_pos(never_open_buf, 0, 0)[1]
vim.api.nvim_exec_autocmds('LspTokenUpdate', { buffer = never_open_buf, modeline = false, data = { token = stars, client_id = stars.client_id } })
vim.cmd('redraw')
local never_folded = vim.api.nvim_win_call(0, function()
  vim.v.foldstart = 1
  return require('org-lsp.folds').foldtext()
end)
check(vim.tbl_contains(never_folded[3][2], '@lsp.type.todoKeyword.org'), 'the TODO keyword of a headline never open in its color')
check(vim.tbl_contains(never_folded[5][2], '@lsp.typemod.headline.level1.org'), 'its title in the color of its level')
wait('the face of its TODO keyword once drawn', function()
  return vim.iter(vim.api.nvim_buf_get_extmarks(never_open_buf, -1, { 0, 0 }, { 0, -1 }, { details = true })):any(function(found)
    return found[4].hl_group == 'OrgLspTodoFace_TODO'
  end)
end)
vim.cmd.edit(startup)
-- A window closed before the server's folds come back (a command that
-- shows a file for a moment, as setting a deadline from the agenda does).
local brief = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '* A', 'a text' }, brief)
vim.v.errmsg = ''
vim.cmd.split(brief)
vim.cmd.close()
vim.wait(500)
eq(vim.v.errmsg, '', 'no error for a window closed before its folds came')
-- A buffer wiped out before a command's edits come back: they go nowhere.
local wiped = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '* A' }, wiped)
vim.cmd.edit(wiped)
local wiped_buf = vim.api.nvim_get_current_buf()
wait('the server on the file', function()
  return #vim.lsp.get_clients({ bufnr = wiped_buf, name = 'org_lsp' }) == 1
end)
local errors = {}
local notify = vim.notify
vim.notify = function(message, level)
  if level == vim.log.levels.ERROR then
    table.insert(errors, message)
  end
end
vim.api.nvim_win_set_cursor(0, { 1, 2 })
require('org-lsp').run('org.meta.return')
vim.cmd('bwipeout! ' .. wiped_buf)
vim.wait(500)
vim.notify = notify
eq({ vim.v.errmsg, errors }, { '', {} }, 'no error for a buffer gone before the edits came')
require('org-lsp').config.startup_folded = nil
vim.cmd.buffer(bufnr)

-- 5. TODO cycling through the default key, from inside the entry's body.
vim.api.nvim_win_set_cursor(0, { 3, 10 })
press('cit')
wait('TODO -> DONE', function()
  return line(2) == tagged('* DONE First *bold*', ':tag:')
end)
eq(vim.api.nvim_win_get_cursor(0), { 3, 10 }, 'the cursor does not move')
-- `.` repeats the action.
press('.')
wait('DONE -> none', function()
  return line(2) == tagged('* First *bold*', ':tag:')
end)
press('ciT')
wait('none -> DONE (backward)', function()
  return line(2) == tagged('* DONE First *bold*', ':tag:')
end)
-- On an empty line, where `g@l` cannot run.
vim.api.nvim_win_set_cursor(0, { 4, 0 })
eq(line(4), '', 'line 4 is empty')
press('cit')
wait('DONE -> none from an empty line', function()
  return line(2) == tagged('* First *bold*', ':tag:')
end)
-- A headline with wide characters, to exercise position encoding in edits.
vim.api.nvim_win_set_cursor(0, { 10, 0 })
press('cit')
wait('keyword inserted before wide characters', function()
  return line(10) == '* TODO Ünïcödé 😀 heading'
end)
-- Tokens follow the edit.
wait('tokens after the edit', function()
  local token = token_at(9, 2)
  return token ~= nil and token.type == 'todoKeyword'
end)
-- Nothing happens before the first headline.
vim.api.nvim_win_set_cursor(0, { 1, 0 })
press('cit')
vim.wait(200)
eq(line(1), '#+TITLE: Sample', 'no action outside a headline')

-- 6. The outline.
local response = client:request_sync('textDocument/documentSymbol', { textDocument = vim.lsp.util.make_text_document_params(bufnr) }, 2000, bufnr)
local symbols = response and response.result or {}
eq(vim.tbl_map(function(symbol) return symbol.name end, symbols), { 'First *bold*', 'Second', 'Ünïcödé 😀 heading' }, 'top-level outline')
eq(symbols[1].children[1].name, 'Child', 'nested outline')
eq(symbols[3].detail, 'TODO', 'outline detail shows the keyword')

-- 7. The plugin can locate the server.
eq(require('org-lsp').server_command(), { server }, 'server command')

-- 8. Keys come from the server's table and can be replaced or removed.
local map = vim.fn.maparg('cit', 'n', false, true)
eq({ map.buffer, map.desc }, { 1, 'Change the TODO state' }, 'cit is buffer-local and described by the server')
require('org-lsp').setup({ mappings = { org = { ['org.todo'] = 'gt', ['org.todo.previous'] = false } } })
local other = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '* TODO other' }, other)
vim.cmd.edit(other)
wait('the server to attach to a second file', function()
  return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) == 1
end)
eq(vim.fn.maparg('gt', 'n', false, true).desc, 'Change the TODO state', 'a configured key replaces the default')
eq(vim.fn.maparg('cit', 'n'), '', 'the default key is not set then')
eq(vim.fn.maparg('ciT', 'n'), '', 'false removes a key')
press('gt')
wait('the configured key to work', function()
  return line(1) == '* DONE other'
end)

-- 9. Priorities, with `.` to go on.
local dated = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '* TODO Call them', 'SCHEDULED: <2026-05-18 Mon 10:58 +1w>', 'Version 7 of the plan.', '', '* Next' }, dated)
vim.cmd.edit(dated)
wait('the server to attach to the dated file', function()
  return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) == 1
end)
local function becomes(number, text, message)
  wait(message .. ': `' .. text .. '`', function()
    -- Run keys that were fed while waiting, as the editor's main loop
    -- does when it is not busy running this script.
    vim.api.nvim_feedkeys('', 'x', false)
    return line(number) == text
  end)
end
vim.api.nvim_win_set_cursor(0, { 2, 3 })
press('ciR')
becomes(1, '* TODO [#B] Call them', 'priority from anywhere in the entry')
press('.')
becomes(1, '* TODO [#A] Call them', '`.` raises it again')
press('cir')
becomes(1, '* TODO [#B] Call them', 'and down')
-- `org-priority` asks which one, one key, as Emacs reads it; a space
-- removes it.
do
  local plugin = require('org-lsp')
  local read_key = plugin.read_key
  local prompts = {}
  local answers = { 'c', ' ', 'b' }
  plugin.read_key = function(prompt, choices)
    table.insert(prompts, { prompt, choices })
    return table.remove(answers, 1)
  end
  press('<Leader>o,')
  becomes(1, '* TODO [#C] Call them', 'the priority typed')
  press('<Leader>o,')
  becomes(1, '* TODO Call them', 'a space removes it')
  press('<Leader>o,')
  becomes(1, '* TODO [#B] Call them', 'and back')
  eq(prompts[1], { 'Priority A-C, SPC to remove' }, 'Org\'s question, one key')
  eq(plugin.prompt_text(prompts[1][1]), 'Priority A-C, SPC to remove: ', 'shown as Emacs shows it')
  plugin.read_key = read_key
end

-- 10. Timestamps: the part under the cursor, with counts and `.`.
vim.api.nvim_win_set_cursor(0, { 2, 21 })
press('<C-a>')
becomes(2, 'SCHEDULED: <2026-05-19 Tue 10:58 +1w>', 'the day')
eq(vim.api.nvim_win_get_cursor(0), { 2, 21 }, 'the cursor stays on the day')
press('3<C-a>')
becomes(2, 'SCHEDULED: <2026-05-22 Fri 10:58 +1w>', 'a count')
press('.')
becomes(2, 'SCHEDULED: <2026-05-25 Mon 10:58 +1w>', '`.` repeats with the count')
press('2.')
becomes(2, 'SCHEDULED: <2026-05-27 Wed 10:58 +1w>', 'a count before `.` replaces it')
press('<C-x>')
becomes(2, 'SCHEDULED: <2026-05-26 Tue 10:58 +1w>', 'down')
vim.api.nvim_win_set_cursor(0, { 2, 30 })
press('<C-a>')
becomes(2, 'SCHEDULED: <2026-05-26 Tue 11:00 +1w>', 'minutes go to the next step of five')
vim.api.nvim_win_set_cursor(0, { 2, 34 })
press('<C-a>')
becomes(2, 'SCHEDULED: <2026-05-26 Tue 11:00 +2w>', 'the repeater')
vim.api.nvim_win_set_cursor(0, { 2, 13 })
press('<S-Up>')
becomes(2, 'SCHEDULED: <2026-05-27 Wed 11:00 +2w>', 'a day later from anywhere in the timestamp')
press('<S-Down>')
becomes(2, 'SCHEDULED: <2026-05-26 Tue 11:00 +2w>', 'and a day earlier')

-- 11. Away from a timestamp the keys keep their own meaning.
local warnings = {}
local notify = vim.notify
vim.notify = function(message)
  table.insert(warnings, message)
end
vim.api.nvim_win_set_cursor(0, { 3, 0 })
press('<C-a>')
becomes(3, 'Version 8 of the plan.', 'Ctrl-A still increments a number')
press('5<C-a>')
becomes(3, 'Version 13 of the plan.', 'with its count')
press('<C-x>')
becomes(3, 'Version 12 of the plan.', 'Ctrl-X still decrements')
press('.')
becomes(3, 'Version 11 of the plan.', 'and `.` repeats that')
eq(line(2), 'SCHEDULED: <2026-05-26 Tue 11:00 +2w>', 'the timestamp is left alone')
eq(warnings, {}, 'without a complaint from the server')
vim.notify = notify

-- 12. Commands that ask for a date open the calendar Emacs shows with the
-- prompt at the bottom, in normal mode; `i` there asks for the answer with
-- `vim.ui.input`.
local function prompt_window()
  for _, win in ipairs(vim.api.nvim_list_wins()) do
    if vim.bo[vim.api.nvim_win_get_buf(win)].filetype == 'org-date' then
      return win
    end
  end
end
local asked
local answer
local input = vim.ui.input
vim.ui.input = function(opts, on_confirm)
  asked = opts
  on_confirm(answer)
end
local function in_calendar()
  vim.api.nvim_feedkeys('', 'x', false)
  return prompt_window() ~= nil and vim.api.nvim_get_current_win() == prompt_window()
end
answer = '2026-06-03'
vim.api.nvim_win_set_cursor(0, { 1, 0 })
vim.cmd('startinsert')
press('<Leader>ois')
wait('the calendar', in_calendar)
eq(asked, nil, 'nothing is asked until `i`')
wait('normal mode in the calendar', function()
  return vim.api.nvim_get_mode().mode == 'n'
end)
press('i')
becomes(2, 'SCHEDULED: <2026-06-03 Wed +2w>', 'scheduled, the repeater kept')
eq({ asked.prompt, asked.default }, { 'SCHEDULED Date+time [2026-05-26]: ', '11:00' }, 'the prompt starts from the old time')
wait('the calendar to close with the answer', function()
  return prompt_window() == nil
end)
asked = nil
press('<Leader>oid')
wait('the calendar again', in_calendar)
press('q')
wait('the calendar to close', function()
  return prompt_window() == nil
end)
eq(line(2), 'SCHEDULED: <2026-06-03 Wed +2w>', 'a cancelled prompt changes nothing')
eq(asked, nil, 'and asked nothing')
answer = '2026-06-01 9:00'
vim.api.nvim_win_set_cursor(0, { 3, 0 })
press('<Leader>oi!')
wait('the calendar for a timestamp', in_calendar)
press('i')
becomes(3, '[2026-06-01 Mon 09:00]Version 11 of the plan.', 'an inactive timestamp')
wait('the cursor after it', function()
  return vim.deep_equal(vim.api.nvim_win_get_cursor(0), { 3, 22 })
end)

-- 13. The calendar Emacs shows with the prompt opens at the bottom. Its
-- keys move the selected day; RET takes it, `i` types an answer that ends
-- with it, `q` cancels.
local function on_prompt_day(day)
  return function()
    vim.api.nvim_feedkeys('', 'x', false)
    local win = prompt_window()
    if not win or vim.api.nvim_get_current_win() ~= win then
      return false
    end
    local row, col = unpack(vim.api.nvim_win_get_cursor(win))
    return vim.api.nvim_get_current_line():sub(col, col + 1) == day
  end
end
answer = nil
vim.api.nvim_win_set_cursor(0, { 1, 0 })
press('<Leader>ois')
wait('the calendar on the scheduled day', on_prompt_day(' 3'))
local lines = vim.api.nvim_buf_get_lines(0, 0, -1, false)
eq(lines[1], '           May 2026                June 2026                July 2026', 'three months, as in Emacs')
eq(lines[#lines], 'SCHEDULED Date+time [2026-06-03]:    => <2026-06-03 Wed>', 'the minibuffer below')
eq(vim.api.nvim_win_get_height(0), #lines, 'as high as its text')
-- Its keys run at once, whatever longer mappings of the user's start
-- with them (`tn`).
eq(vim.fn.maparg('t', 'n', false, true).nowait, 1, 'the calendar keys do not wait')
press('l')
wait('a day later', on_prompt_day(' 4'))
press('<CR>')
becomes(2, 'SCHEDULED: <2026-06-04 Thu +2w>', 'the day taken with RET')
wait('the calendar to close', function()
  return prompt_window() == nil
end)
press('<Leader>ois')
wait('the calendar again', on_prompt_day(' 4'))
press('j')
wait('a week later', on_prompt_day('11'))
answer = '9:00'
press('i')
wait('the minibuffer prompt', function()
  vim.api.nvim_feedkeys('', 'x', false)
  return asked.prompt == 'SCHEDULED Date+time [2026-06-04]: '
end)
becomes(2, 'SCHEDULED: <2026-06-11 Thu 09:00 +2w>', 'the typed time on the selected day')
wait('the calendar to close after typing', function()
  return prompt_window() == nil
end)
answer = nil
press('<Leader>ois')
wait('the calendar once more', function()
  return prompt_window() ~= nil
end)
-- The plugin highlights the calendar itself, in the same moment as its
-- text changes: the field of the time being picked stays marked.
local function marked(pattern)
  local bufnr = vim.api.nvim_win_get_buf(prompt_window())
  local namespace = vim.api.nvim_create_namespace('org_lsp_prompt_highlights')
  for row, text in ipairs(vim.api.nvim_buf_get_lines(bufnr, 0, -1, false)) do
    local start, _, at = text:find(pattern)
    local col = at or start
    if col then
      local marks = vim.api.nvim_buf_get_extmarks(bufnr, namespace, { row - 1, col - 1 }, { row - 1, col - 1 }, {
        details = true,
        overlap = true,
      })
      return vim.tbl_contains(marks, function(mark)
        return mark[4].hl_group == '@lsp.type.calendarSelected.org-date'
      end, { predicate = true })
    end
  end
  return false
end
press('t')
wait('the hour picked', function()
  vim.api.nvim_feedkeys('', 'x', false)
  return marked('Time: ()09') and not marked('Time: %d%d:()')
end)
press('k')
wait('an hour later', function()
  vim.api.nvim_feedkeys('', 'x', false)
  return marked('Time: ()10')
end)
press('l')
wait('the minute picked', function()
  vim.api.nvim_feedkeys('', 'x', false)
  return marked('Time: %d%d:()') and not marked('Time: ()10')
end)
press('q')
wait('the calendar to close when cancelled', function()
  return prompt_window() == nil
end)
eq(line(2), 'SCHEDULED: <2026-06-11 Thu 09:00 +2w>', 'cancelling changes nothing')
-- `cid` changes the timestamp at the cursor, and the cursor stays where it
-- was in it.
vim.api.nvim_win_set_cursor(0, { 2, 21 })
press('cid')
wait('the calendar for cid', on_prompt_day('11'))
press('l')
wait('a day later for cid', on_prompt_day('12'))
press('<CR>')
becomes(2, 'SCHEDULED: <2026-06-12 Fri 09:00 +2w>', 'changed with cid')
wait('the calendar to close after cid', function()
  return prompt_window() == nil
end)
-- The cursor back on the day once the edit is in.
wait('the cursor to stay on the day', function()
  return vim.deep_equal(vim.api.nvim_win_get_cursor(0), { 2, 21 })
end)
-- A count moves the day that many times (`3l`), as Emacs's calendar takes
-- a prefix argument. What is typed at the prompt shows on the calendar's
-- last line while it is typed, as `org-read-date` shows its meaning in the
-- minibuffer; keys typed ahead of the prompt (a mapping, a macro) answer
-- it.
press('<Leader>ois')
wait('the calendar to type in', on_prompt_day('12'))
press('3l')
wait('three days later', on_prompt_day('15'))
-- The answer typed so far, as Neovim's own `vim.ui.input` has it.
local confirm
vim.ui.input = function(_, on_confirm)
  confirm = on_confirm
end
press('i')
wait('the prompt', function()
  return confirm ~= nil
end)
local getcmdline = vim.fn.getcmdline
vim.fn.getcmdline = function()
  return 'fri'
end
vim.api.nvim_exec_autocmds('CmdlineChanged', {})
vim.fn.getcmdline = getcmdline
local function last_line()
  local win = prompt_window()
  return win and vim.api.nvim_buf_get_lines(vim.api.nvim_win_get_buf(win), -2, -1, false)[1]
end
-- (`fri` is the Friday after today, whatever day the test runs.)
wait('the answer shown as it is typed', function()
  return (last_line() or ''):match('^SCHEDULED Date%+time %[2026%-06%-12%]: fri    => <%d+%-%d+%-%d+ Fri>$') ~= nil
end)
confirm('fri')
vim.ui.input = input
wait('scheduled as typed', function()
  return line(2):match('^SCHEDULED: <%d+%-%d+%-%d+ Fri %+2w>$') ~= nil
end)
wait('the calendar to close after the typed answer', function()
  return prompt_window() == nil
end)
-- RET and the keys after it in one go: the calendar is gone before they
-- run.
local before = vim.api.nvim_buf_line_count(0)
press('<Leader>ois')
wait('the calendar before RET and o', function()
  return prompt_window() ~= nil and vim.api.nvim_get_current_win() == prompt_window()
end)
press('l<CR>oNew line<Esc>')
wait('the day taken', function()
  return line(2):match('^SCHEDULED: <%d+%-%d+%-%d+ Sat %+2w>$') ~= nil
end)
wait('the line typed in the file', function()
  return vim.api.nvim_buf_line_count(0) == before + 1 and line(3) == 'New line'
end)
vim.cmd('undo')
-- A document the server asks to show while text may not change (an
-- 'indentexpr' that waits for the server, and runs the requests that came
-- meanwhile) is shown once that is over.
do
  local other = vim.fn.tempname() .. '.org'
  vim.fn.writefile({ '* Other' }, other)
  local here = vim.api.nvim_get_current_buf()
  local indentexpr = vim.bo.indentexpr
  local shown_result
  function _G.OrgLspTestIndent()
    local params = { uri = uri_lib.from_fname(other) }
    shown_result = require('org-lsp.view').handlers['window/showDocument'](nil, params, { client_id = client.id })
    return 0
  end
  vim.bo.indentexpr = 'v:lua.OrgLspTestIndent()'
  press('o<Esc>')
  eq(shown_result, { success = true }, 'answered at once')
  wait('the document shown after', function()
    return vim.api.nvim_buf_get_name(0) == other
  end)
  vim.api.nvim_set_current_buf(here)
  vim.bo.indentexpr = indentexpr
  vim.cmd('undo')
end

-- 14. With keys on the keywords, `org.todo` (`cit` by default, `gt` as
-- configured above) asks for one key (`org-todo`'s fast selection); a
-- state that records a note asks for its text.
local keyed = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '#+TODO: TODO(t) WAIT(w@/!) | DONE(d!)', '* TODO Call them' }, keyed)
vim.cmd.edit(keyed)
wait('the server to attach to the file with keys', function()
  return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) == 1
end)
local plugin = require('org-lsp')
local read_key = plugin.read_key
local shown, offered
plugin.read_key = function(prompt, choices)
  shown = prompt
  offered = vim.tbl_map(function(choice)
    return choice.key .. ' ' .. choice.label
  end, choices)
  return 'w'
end
local keyed_buf = vim.api.nvim_get_current_buf()
vim.api.nvim_win_set_cursor(0, { 2, 0 })
press('gt')
-- The note is written in a buffer of its own, as in Emacs's `*Org Note*`.
wait('the note buffer', function()
  return vim.fs.basename(vim.api.nvim_buf_get_name(0)) == 'CAPTURE-Note.org'
end)
eq(vim.api.nvim_buf_get_lines(0, 0, -1, false), { '# Insert note for state change from "TODO" to "WAIT".', '', '' }, 'what the note is for')
eq(vim.api.nvim_win_get_cursor(0), { 3, 0 }, 'the note goes on the third line')
vim.api.nvim_buf_set_lines(0, 2, 3, false, { 'Waiting for Bob' })
press('<C-c>')
wait('the note under the headline', function()
  local lines = vim.api.nvim_buf_get_lines(keyed_buf, 0, -1, false)
  return lines[2] == '* WAIT Call them'
    and (lines[3] or ''):match('^%- State "WAIT"       from "TODO"       %[.*%] \\\\$') ~= nil
end)
eq(vim.api.nvim_buf_get_lines(keyed_buf, 3, 4, false), { '  Waiting for Bob' }, 'with its text')
wait('the note buffer to close', function()
  return vim.api.nvim_get_current_buf() == keyed_buf
end)
eq(shown, 'Select a TODO state', 'what is asked')
eq(offered, { 't TODO', 'w WAIT', 'd DONE', '  clear' }, 'the keys offered')
-- A key that selects nothing changes nothing.
plugin.read_key = function()
  return 'x'
end
press('gt')
vim.wait(200)
eq(line(2), '* WAIT Call them', 'an unknown key quits')
plugin.read_key = read_key
-- `org-use-fast-todo-selection` `expert`: the keys in the prompt, which
-- shows alone, no window listing them.
local windows = #vim.api.nvim_list_wins()
vim.api.nvim_feedkeys('t', 'n', false)
eq(plugin.read_key('[a-z..]:Set [SPC]:clear\n{[t] TODO }', { { key = 't', label = 'TODO' } }, true), 't', 'the key read')
eq(#vim.api.nvim_list_wins(), windows, 'no window for the choices')
-- Prompts that are Emacs's own words show as they are, titles with `: `.
eq(plugin.prompt_text('Select a TODO state'), 'Select a TODO state: ', 'a title')
eq(plugin.prompt_text('Execute this? '), 'Execute this? ', "Emacs's words")
eq(plugin.prompt_text('Tags :work:'), 'Tags :work: ', 'a title ending in a colon')
-- `:Org` completes word by word.
eq(vim.fn.getcompletion('Org agenda li', 'cmdline'), { 'list' }, 'the next word')
check(vim.tbl_contains(vim.fn.getcompletion('Org agenda ', 'cmdline'), 'dispatch'), 'the words of the agenda')
eq(vim.fn.getcompletion('Org schedule ', 'cmdline'), { 'delay', 'remove' }, 'the words after schedule')
eq(vim.fn.getcompletion('Org indent.m', 'cmdline'), { 'indent.mode' }, 'a name with dots')
eq(vim.fn.getcompletion('Org schedule.', 'cmdline'), { 'schedule.delay', 'schedule.remove' }, 'the words after a dot')

-- 14b. `<Leader>ot` sets tags a key at a time, each turning its tag on or
-- off, until RET; the tags go to their column.
local tagged_file = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '#+TAGS: work(w) home(h)', '* Task' }, tagged_file)
vim.cmd.edit(tagged_file)
wait('the server for tags', function()
  return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) == 1
end)
local keys, prompts = { 'w', 'h', '\r' }, {}
plugin.read_key = function(prompt)
  table.insert(prompts, prompt)
  return table.remove(keys, 1)
end
vim.api.nvim_win_set_cursor(0, { 2, 0 })
press('<Leader>ot')
wait('the tags set', function()
  return line(2) == tagged('* Task', ':work:home:')
end)
eq(prompts, { 'Tags', 'Tags :work:', 'Tags :work:home:' }, 'the tags so far in each prompt')
plugin.read_key = read_key
vim.cmd('silent! write')

-- 15. `<Leader>or` refiles the subtree under a target picked from a list.
local refiled = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '* Inbox', '** Call Bob', 'Notes.', '* Projects', '** Alpha' }, refiled)
vim.cmd.edit(refiled)
wait('the server to attach to the file to refile in', function()
  return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) == 1
end)
local select = vim.ui.select
local offered, asked_to
vim.ui.select = function(items, opts, on_choice)
  offered = vim.tbl_map(opts.format_item, items)
  asked_to = opts.prompt
  on_choice(items[2])
end
vim.api.nvim_win_set_cursor(0, { 3, 0 })
press('<Leader>or')
becomes(4, '** Call Bob', 'the subtree under its new parent')
eq(vim.api.nvim_buf_get_lines(0, 0, -1, false), { '* Inbox', '* Projects', '** Alpha', '** Call Bob', 'Notes.' }, 'moved as the last child')
eq(offered, { 'Inbox', 'Projects' }, 'the top-level headlines of the file')
eq(asked_to, 'Refile subtree "Call Bob" to: ', 'what is refiled')
vim.ui.select = select

-- 16. A key is read with the choices shown in a window, which goes when
-- the key is typed.
local windows = #vim.api.nvim_list_wins()
local listed
local open_win = vim.api.nvim_open_win
vim.api.nvim_open_win = function(buf, enter, config)
  listed = { lines = vim.api.nvim_buf_get_lines(buf, 0, -1, false), title = config.title }
  return open_win(buf, enter, config)
end
vim.api.nvim_feedkeys('m', 'n', false)
local key = plugin.read_key('Select a capture template', { { key = 't', label = 'Task' }, { key = 'm', label = 'Meetings...' } })
vim.api.nvim_open_win = open_win
eq(key, 'm', 'the key typed')
eq(listed, { lines = { '[t] Task', '[m] Meetings...' }, title = ' Select a capture template ' }, 'the choices shown')
eq(#vim.api.nvim_list_wins(), windows, 'the window of choices is closed')
vim.api.nvim_feedkeys(vim.keycode('<Esc>'), 'n', false)
eq(plugin.read_key('Select a TODO state', { { key = 't', label = 'TODO' } }), nil, '<Esc> gives up')

-- The TODO keywords show in their faces, as `org-fast-todo-selection`
-- shows them: a face of its own, or that of a TODO or done keyword.
local colored
vim.api.nvim_open_win = function(buf, enter, config)
  local marks = vim.api.nvim_buf_get_extmarks(buf, -1, 0, -1, { details = true })
  colored = vim.tbl_map(function(mark)
    return { mark[2], mark[3], mark[4].hl_group }
  end, marks)
  return open_win(buf, enter, config)
end
vim.api.nvim_feedkeys(vim.keycode('<Esc>'), 'n', false)
plugin.read_key('Select a TODO state', {
  { key = 't', label = 'TODO', highlight = 'todoKeyword' },
  { key = 'w', label = 'WAIT', highlight = 'todoKeyword', face = { foreground = '#ff8800' } },
  { key = 'd', label = 'DONE', highlight = 'todoKeyword.done' },
  { key = ' ', label = 'clear' },
})
vim.api.nvim_open_win = open_win
eq(colored, {
  { 0, 0, 'Special' },
  { 0, 4, '@lsp.type.todoKeyword.org' },
  { 1, 0, 'Special' },
  { 1, 4, 'OrgLspTodoFace_WAIT' },
  { 2, 0, 'Special' },
  { 2, 4, '@lsp.typemod.todoKeyword.done.org' },
  { 3, 0, 'Special' },
}, 'the keywords in their faces')

-- 18. What the server marks hidden is concealed: a link shows its
-- description, as `org-link-descriptive` shows it.
local linked = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '* Read [[https://example.org][the site]] now' }, linked)
vim.cmd.edit(linked)
wait('the server to attach to the file with a link', function()
  return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) == 1
end)
eq(vim.wo.conceallevel, 2, 'conceallevel in Org windows')
local function concealed()
  local found = {}
  local client = vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' })[1]
  local namespace = vim.api.nvim_create_namespace('nvim.lsp.semantic_tokens:' .. client.id)
  for _, mark in ipairs(vim.api.nvim_buf_get_extmarks(0, namespace, 0, -1, { details = true })) do
    if mark[4].conceal then
      table.insert(found, vim.api.nvim_buf_get_text(0, mark[2], mark[3], mark[4].end_row, mark[4].end_col, {})[1])
    end
  end
  return found
end
wait('the link to be concealed', function()
  vim.cmd.redraw()
  return #concealed() == 2
end)
eq(concealed(), { '[[https://example.org][', ']]' }, 'the brackets and the target are concealed')

-- 19. Clocking: `<Leader>oxi` writes the clock line in a drawer, the
-- statusline shows the clock as Emacs's mode line does, `<Leader>oxo`
-- stops it.
local clocked = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '* TODO Write it', ':PROPERTIES:', ':EFFORT: 1:00', ':END:' }, clocked)
vim.cmd.edit(clocked)
wait('the server to attach to the file to clock', function()
  return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) == 1
end)
eq(require('org-lsp').clock_status(), '', 'no clock runs')
press('<Leader>oxi')
wait('the clock line in its drawer', function()
  vim.api.nvim_feedkeys('', 'x', false)
  return line(5) == ':LOGBOOK:' and (line(6) or ''):match('^CLOCK: %[%d+%-%d+%-%d+ %a+ %d+:%d+%]$') ~= nil
end)
wait('the clock in the statusline', function()
  return require('org-lsp').clock_status():match('^%[0:0%d/1:00%] %(Write it%)$') ~= nil
end)
press('<Leader>oxo')
wait('the clock to stop', function()
  vim.api.nvim_feedkeys('', 'x', false)
  return (line(6) or ''):match('%]%-%-%[.*%] =>%s+%d+:%d%d$') ~= nil
end)
wait('the statusline to drop the clock', function()
  return require('org-lsp').clock_status() == ''
end)

-- 20. Indentation by the server: a line opened below a list item starts
-- at the item's text, as Org's RET has it, and `==` re-indents a line as
-- `org-indent-region` does. `gq` is left to wrap text.
local indented = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '* Head', '- item', '     stray' }, indented)
vim.cmd.edit(indented)
wait('the server to attach to the file to indent', function()
  return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) == 1
end)
eq(vim.bo.indentexpr, "v:lua.require'org-lsp.indent'.expr()", 'indentexpr asks the server')
eq(vim.bo.formatexpr, '', 'gq wraps text')
vim.api.nvim_win_set_cursor(0, { 2, 0 })
press('obody<Esc>')
eq(line(3), '  body', 'a new line in a list item starts at its text')
vim.api.nvim_win_set_cursor(0, { 4, 0 })
press('==')
wait('the stray line to be re-indented', function()
  vim.api.nvim_feedkeys('', 'x', false)
  return line(4) == '  stray'
end)

-- 21. A file with `org-indent-mode` shows indented by level, without
-- changing it: the text under a headline lines up with its title, and the
-- leading stars are hidden.
local virtual = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '#+STARTUP: indent', '* A', 'text', '** B and a title that wraps', 'body that goes on to wrap' }, virtual)
vim.cmd.edit(virtual)
local virtual_ns = vim.api.nvim_create_namespace('org_lsp_virtual_indent')
local function prefixes()
  local found = {}
  for _, mark in ipairs(vim.api.nvim_buf_get_extmarks(0, virtual_ns, 0, -1, { details = true })) do
    local details = mark[4]
    if details.virt_text then
      table.insert(found, { mark[2], #details.virt_text[1][1] })
    elseif details.conceal then
      table.insert(found, { mark[2], 'star', mark[3] })
    end
  end
  return found
end
wait('the lines indented', function()
  return #prefixes() > 0
end)
eq(prefixes(), { { 2, 2 }, { 3, 1 }, { 3, 'star', 0 }, { 4, 4 } }, 'the text below A at 2, B after 1 column, one star hidden')
eq(line(3), 'text', 'the file is not changed')
-- A line that wraps goes on under its text, past the prefix
-- (`wrap-prefix`): in a window of 24 columns, `** B and a title that` then
-- `wraps` under its title, and the text below B under its first words.
vim.cmd('vsplit')
vim.cmd('vertical resize 24')
vim.wo.wrap = true
vim.wo.linebreak = true
vim.api.nvim_win_set_cursor(0, { 1, 0 })
-- What the window resized does, which headless Neovim, drawing no
-- screen, does not send.
vim.cmd('doautocmd WinResized')
vim.cmd('redraw')
local function screen_line(row)
  local text = ''
  for col = 1, 24 do
    text = text .. vim.fn.screenstring(row, col)
  end
  return text
end
local headline_row = vim.fn.screenpos(0, 4, 1).row
eq({ screen_line(headline_row), screen_line(headline_row + 1) }, {
  '  * B and a title that  ',
  '    wraps               ',
}, 'the wrapped part of the headline under its title')
local body_row = vim.fn.screenpos(0, 5, 1).row
eq({ screen_line(body_row), screen_line(body_row + 1) }, {
  '    body that goes on   ',
  '    to wrap             ',
}, 'the wrapped part of the text under its first words')
vim.cmd('close')
-- `org.indent.mode` (`M-x org-indent-mode`) turns it off over the file's
-- `#+STARTUP:`, and on again.
require('org-lsp').run('org.indent.mode')
wait('the prefixes gone', function()
  return #prefixes() == 0
end)
require('org-lsp').run('org.indent.mode')
wait('the prefixes back', function()
  return #prefixes() > 0
end)
eq(prefixes(), { { 2, 2 }, { 3, 1 }, { 3, 'star', 0 }, { 4, 4 } }, 'indented as before')

-- 21b. `org_fontify_whole_heading_line`: each headline's line is in the
-- look of its level to the edge of the window; past `org_n_level_faces`
-- (2) a headline keeps the last look, without `org_cycle_level_faces`.
local whole = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '* A', 'text', '** B', '*** C' }, whole)
vim.cmd.edit(whole)
local whole_buf = vim.api.nvim_get_current_buf()
local line_ns = vim.api.nvim_create_namespace('org_lsp_line_highlights')
local function whole_lines()
  local found = {}
  for _, mark in ipairs(vim.api.nvim_buf_get_extmarks(0, line_ns, 0, -1, { details = true })) do
    table.insert(found, { mark[2], mark[4].line_hl_group })
  end
  return found
end
wait('the headlines highlighted to the edge', function()
  return #whole_lines() == 3
end)
eq(whole_lines(), {
  { 0, '@lsp.typemod.headline.level1.org' },
  { 2, '@lsp.typemod.headline.level2.org' },
  { 3, '@lsp.typemod.headline.level2.org' },
}, 'each headline line in the look of its level')
wait('the tokens of the level faces', function()
  local tokens = vim.lsp.semantic_tokens.get_at_pos(whole_buf, 3, 0) or {}
  return tokens[1] ~= nil and tokens[1].modifiers.level2 == true
end)

-- 21c. `org-toggle-custom-properties-visibility`: the properties of
-- `org_custom_properties` hidden, whole lines, and shown again; the hidden
-- lines go with the text.
local custom = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '* A', ':PROPERTIES:', ':ID: 1', ':CATEGORY: x', ':END:', 'text' }, custom)
vim.cmd.edit(custom)
local custom_buf = vim.api.nvim_get_current_buf()
wait('the server on the file', function()
  return #vim.lsp.get_clients({ bufnr = custom_buf, name = 'org_lsp' }) == 1
end)
vim.api.nvim_win_set_cursor(0, { 6, 0 })
require('org-lsp').run('org.custom.properties.toggle')
wait('the ID hidden', function()
  return #require('org-lsp.hidden').lines(custom_buf) == 1
end)
eq(require('org-lsp.hidden').lines(custom_buf), { 2 }, 'the line of the ID hidden')
vim.cmd('redraw')
eq(vim.fn.screenstring(vim.fn.screenpos(0, 4, 1).row - 1, 1), ':', 'the line above it is the drawer\'s first')
eq(vim.api.nvim_win_text_height(0, { start_row = 2, end_row = 2 }).all, 0, 'the line takes no room')
vim.api.nvim_buf_set_lines(custom_buf, 0, 0, false, { 'new' })
eq(require('org-lsp.hidden').lines(custom_buf), { 3 }, 'the hidden line goes with the text')
require('org-lsp').run('org.custom.properties.toggle')
wait('the ID shown again', function()
  return #require('org-lsp.hidden').lines(custom_buf) == 0
end)
vim.cmd('silent! undo')

-- An entity shows as its character off the cursor's line, as links do:
-- its text concealed, its last character replaced. Gone with the entity.
local pretty = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '#+STARTUP: entitiespretty', '* A', 'x \\alpha y' }, pretty)
vim.cmd.edit(pretty)
local display_ns = vim.api.nvim_create_namespace('org_lsp_display')
local function displayed()
  local found = {}
  for _, mark in ipairs(vim.api.nvim_buf_get_extmarks(0, display_ns, 0, -1, { details = true })) do
    table.insert(found, { mark[2], mark[3], mark[4].end_col, mark[4].conceal })
  end
  return found
end
wait('the entity shown as its character', function()
  return #displayed() > 0
end)
eq(displayed(), {
  { 2, 2, 3, '' },
  { 2, 3, 4, '' },
  { 2, 4, 5, '' },
  { 2, 5, 6, '' },
  { 2, 6, 7, '' },
  { 2, 7, 8, 'α' },
}, '\\alpha hidden but its last character, shown as α')
vim.api.nvim_buf_set_lines(0, 2, 3, false, { 'x alpha y' })
wait('nothing shown once the entity is gone', function()
  return #displayed() == 0
end)
-- A bullet of org-bullets takes the look of the token the server names:
-- its replacing character is in the token's highlight group.
local display_client = vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' })[1]
require('org-lsp.display').show(display_client, {
  uri = uri_lib.from_buf(0),
  version = vim.lsp.util.buf_versions[vim.api.nvim_get_current_buf()],
  items = { { 1, 0, 1, 1, '◉', 'stars.level1' }, { 2, 0, 2, 1, 'χ' } },
})
local looks = {}
for _, mark in ipairs(vim.api.nvim_buf_get_extmarks(0, display_ns, 0, -1, { details = true })) do
  table.insert(looks, { mark[2], mark[4].conceal, mark[4].hl_group })
end
eq(looks, { { 1, '◉', '@lsp.typemod.stars.level1.org' }, { 2, 'χ', 'OrgLspDisplay' } },
  'the bullet in the group of its level, the rest in OrgLspDisplay')

-- 22. `g?` lists the keys of the buffer, the user's own among them, in a
-- window that `q` closes.
local before_help = vim.api.nvim_get_current_win()
press('g?')
check(vim.api.nvim_win_get_config(0).relative ~= '', 'the help is a floating window')
local help = vim.api.nvim_buf_get_lines(0, 0, -1, false)
eq(help[1], 'Org file', 'the help starts with the keys of Org files')
check(vim.iter(help):any(function(text)
  return text:match('^  gt%s+Change the TODO state$') ~= nil
end), 'the key set in the configuration is listed with what it does:\n' .. table.concat(help, '\n'))
check(vim.iter(help):any(function(text)
  return text:match('^  g%?%s+Show the keys$') ~= nil
end), 'g? itself is listed')
check(vim.tbl_contains(help, 'Anywhere'), 'the global keys follow')
press('q')
eq(vim.api.nvim_get_current_win(), before_help, 'q closes the help')

-- 23. RET in insert mode is Org's: a headline splits with its tags kept,
-- a table goes to the next row, and in a source block's code it is RET.
local returns = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '* TODO Write the report :work:', '| a | bb |', '#+begin_src sh', 'echo', '#+end_src' }, returns)
vim.cmd.edit(returns)
wait('the server for RET', function()
  return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) == 1
end)
vim.api.nvim_win_set_cursor(0, { 1, 11 })
press('a<CR>x<Esc>')
eq(vim.api.nvim_buf_get_lines(0, 0, 2, false), { '* TODO Write' .. (' '):rep(59) .. ':work:', 'xthe report' },
  'the title split, the tags kept in their column')
vim.api.nvim_win_set_cursor(0, { 3, 6 })
press('a<CR>y<Esc>')
eq(vim.api.nvim_buf_get_lines(0, 2, 4, false), { '| a | bb |', '|   | y   |' }, 'a new row, the cursor in its column')
vim.api.nvim_win_set_cursor(0, { 6, 3 })
press('a<CR>z<Esc>')
eq(vim.api.nvim_buf_get_lines(0, 5, 7, false), { 'echo', '  z' }, 'in code, RET is RET (indented as the block content)')
-- Where RET does not apply, another plugin's mapping of `<CR>` (a global
-- one, as autopairs plugins make) does what it does; `<S-CR>` is RET too,
-- but for making the next item on a list item.
vim.keymap.set('i', '<CR>', '<CR>#')
vim.api.nvim_win_set_cursor(0, { 7, 2 })
press('a<CR>w<Esc>')
eq(vim.api.nvim_buf_get_lines(0, 6, 8, false), { '  z', '  #w' }, 'the global mapping of <CR> in code')
vim.api.nvim_win_set_cursor(0, { 2, 4 })
press('a<S-CR>v<Esc>')
eq(vim.api.nvim_buf_get_lines(0, 1, 3, false), { 'xthe', 'vreport' }, '<S-CR> is RET, the plugin\'s and not the global one')
-- With a completion menu open, `<CR>` is the menu's, and `<S-CR>` still
-- RET: the entry taken, then the next row.
local completed = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '| alpha | alps |', '| al |' }, completed)
vim.cmd.edit(completed)
wait('the server for RET with a completion menu', function()
  return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) == 1
end)
vim.api.nvim_win_set_cursor(0, { 2, 4 })
press('i<C-n><S-CR>z<Esc>')
eq(vim.api.nvim_buf_get_lines(0, 0, -1, false), { '| alpha | alps |', '| alpha |      |', '| z      |      |' },
  '<S-CR> with the menu open')
vim.cmd('silent! write')
-- On a list item, `<S-CR>` makes the next item, numbered; `<CR>` is Org's
-- RET, a new line in the item.
local listed = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '1. one', '2. two' }, listed)
vim.cmd.edit(listed)
wait('the server for <S-CR> on a list', function()
  return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) == 1
end)
vim.api.nvim_win_set_cursor(0, { 1, 0 })
press('A<S-CR>next<Esc>')
eq(vim.api.nvim_buf_get_lines(0, 0, -1, false), { '1. one', '2. next', '3. two' }, '<S-CR> makes the next item')
press('A<CR>more<Esc>')
eq(vim.api.nvim_buf_get_lines(0, 0, -1, false), { '1. one', '2. next', '   more', '3. two' }, '<CR> stays in the item')
vim.cmd('silent! write')
vim.cmd.edit(returns)
-- One that maps `<CR>` again reaches Vim's own key, not the plugin's again.
vim.keymap.set('i', '<CR>', '<CR>%', { remap = true })
vim.api.nvim_win_set_cursor(0, { 9, 4 })
press('a<CR>u<Esc>')
eq(vim.api.nvim_buf_get_lines(0, 8, 10, false), { '  #w', '  %u' }, 'a remapping global <CR> in code, without a loop')
vim.keymap.del('i', '<CR>')

-- 23b. `<Leader><CR>` is M-RET: below the cursor's line, a new item in a
-- list, a heading on a headline, and typing goes on there in insert mode. `<Leader>oit` puts a TODO heading after the subtree. (A
-- script never gets back to Neovim's main loop, where insert mode would
-- start: what the plugin asks of it is what can be seen here.)
local inserted = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '* TODO Write :work:', '- one', '** Sub', '* Next' }, inserted)
vim.cmd.edit(inserted)
wait('the server for M-RET', function()
  return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) == 1
end)
local started
local command = vim.cmd
vim.cmd = setmetatable({}, {
  __index = command,
  __call = function(_, text)
    -- Recorded, not run: insert mode would wait for the next test's keys.
    if type(text) == 'string' and text:match('^startinsert') then
      started = text
      return
    end
    return command(text)
  end,
})
vim.api.nvim_win_set_cursor(0, { 2, 4 })
press('<Leader><CR>')
wait('the new item', function()
  return line(3) == '- '
end)
eq(vim.api.nvim_buf_get_lines(0, 0, -1, false), { '* TODO Write :work:', '- one', '- ', '** Sub', '* Next' },
  'a new item after the one')
eq({ vim.api.nvim_win_get_cursor(0)[1], started }, { 3, 'startinsert!' }, 'typing goes on after its bullet')
started = nil
vim.api.nvim_win_set_cursor(0, { 1, 0 })
press('<Leader>oit')
wait('the TODO heading after the subtree', function()
  return line(5) == '* TODO '
end)
eq({ vim.api.nvim_win_get_cursor(0)[1], started }, { 5, 'startinsert!' }, 'typing goes on in the new heading')
vim.cmd('silent! write')
-- On a numbered item's bullet, the next item goes after the item, its
-- text left whole and those after it renumbered; in a table, a new row
-- below.
local numbered = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '1. one', '   more', '2. two', '', '| a | bb |', '| c | d  |' }, numbered)
command.edit(numbered)
wait('the server for M-RET in a numbered list', function()
  return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) == 1
end)
vim.api.nvim_win_set_cursor(0, { 1, 0 })
started = nil
press('<Leader><CR>')
wait('the new numbered item', function()
  return line(3) == '2. '
end)
eq(vim.api.nvim_buf_get_lines(0, 0, 5, false), { '1. one', '   more', '2. ', '3. two', '' }, 'below the item, numbered')
eq({ vim.api.nvim_win_get_cursor(0)[1], started }, { 3, 'startinsert!' }, 'typing goes on after its number')
vim.api.nvim_win_set_cursor(0, { 6, 2 })
press('<Leader><CR>')
wait('the new row', function()
  return line(7) == '|   |    |'
end)
eq(vim.api.nvim_buf_get_lines(0, 5, -1, false), { '| a | bb |', '|   |    |', '| c | d  |' }, 'a row below')
eq(vim.api.nvim_win_get_cursor(0), { 7, 2 }, 'in its first field')
vim.cmd = command
vim.cmd('silent! write')

-- 23d. Structure editing: `>>` and `<<` demote and promote a headline,
-- `>s` and `<s` its subtree, `<Leader>oJ` and `<Leader>oK` move it; off a
-- headline `>>` shifts the line as Vim does.
local structure = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '* A', '** B', 'text', '*** C', '** D' }, structure)
vim.cmd.edit(structure)
wait('the server for structure editing', function()
  return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) == 1
end)
vim.api.nvim_win_set_cursor(0, { 2, 0 })
press('>>')
wait('the headline demoted', function()
  return line(2) == '*** B'
end)
press('<<')
wait('and promoted back', function()
  return line(2) == '** B'
end)
press('>s')
wait('the subtree demoted', function()
  return line(2) == '*** B' and line(4) == '**** C'
end)
press('<s')
wait('and promoted back', function()
  return line(2) == '** B' and line(4) == '*** C'
end)
press('<Leader>oJ')
wait('the subtree moved down', function()
  return vim.deep_equal(vim.api.nvim_buf_get_lines(0, 0, -1, false), { '* A', '** D', '** B', 'text', '*** C' })
end)
eq(vim.api.nvim_win_get_cursor(0)[1], 3, 'the cursor goes with it')
press('<Leader>oK')
wait('and up again', function()
  return vim.deep_equal(vim.api.nvim_buf_get_lines(0, 0, -1, false), { '* A', '** B', 'text', '*** C', '** D' })
end)
vim.bo.shiftwidth = 2
vim.api.nvim_win_set_cursor(0, { 3, 0 })
press('>>')
wait('the text line shifted as Vim shifts it', function()
  vim.api.nvim_feedkeys('', 'x', false)
  return line(3) == '  text'
end)
vim.cmd('silent! write')

-- 23h. On list items: `>>` and `<<` indent and outdent the item,
-- `<Leader>oJ` moves it with the cursor, `<S-Right>` cycles the bullets,
-- and `<C-Space>` (`C-c C-c`) renumbers the list.
local items = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '- a', '- b', '  - c', '- d' }, items)
vim.cmd.edit(items)
wait('the server for list items', function()
  return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) == 1
end)
vim.api.nvim_win_set_cursor(0, { 2, 2 })
press('>>')
wait('the item indented', function()
  return line(2) == '  - b'
end)
press('<<')
wait('and outdented back', function()
  return line(2) == '- b'
end)
press('<Leader>oJ')
wait('the item moved down', function()
  return vim.deep_equal(vim.api.nvim_buf_get_lines(0, 0, -1, false), { '- a', '- d', '- b', '  - c' })
end)
eq(vim.api.nvim_win_get_cursor(0), { 3, 2 }, 'the cursor goes with it')
press('<S-Right>')
wait('the bullets cycled', function()
  return vim.deep_equal(vim.api.nvim_buf_get_lines(0, 0, -1, false), { '+ a', '+ d', '+ b', '  - c' })
end)
vim.api.nvim_buf_set_lines(0, 0, -1, false, { '1. a', '3. b', '7. c' })
vim.api.nvim_win_set_cursor(0, { 2, 1 })
press('<C-Space>')
wait('the list renumbered', function()
  return vim.deep_equal(vim.api.nvim_buf_get_lines(0, 0, -1, false), { '1. a', '2. b', '3. c' })
end)
vim.cmd('silent! write')

-- 23i. In a table: `<Tab>` aligns it and goes to the next field, making a
-- row past the last; `>>` moves the column right, and the formulas follow.
local tables = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '|a|bb|', '|1|2|', '#+TBLFM: $2=$1*2' }, tables)
vim.cmd.edit(tables)
wait('the server for tables', function()
  return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) == 1
end)
vim.api.nvim_win_set_cursor(0, { 2, 3 })
press('<Tab>')
wait('the table aligned and a row made', function()
  return vim.deep_equal(
    vim.api.nvim_buf_get_lines(0, 0, -1, false),
    { '| a | bb |', '| 1 |  2 |', '|   |    |', '#+TBLFM: $2=$1*2' }
  )
end)
eq(vim.api.nvim_win_get_cursor(0), { 3, 2 }, 'the cursor in the new row')
vim.api.nvim_win_set_cursor(0, { 1, 2 })
press('>>')
wait('the column moved right', function()
  return vim.deep_equal(
    vim.api.nvim_buf_get_lines(0, 0, -1, false),
    { '| bb | a |', '|  2 | 1 |', '|    |   |', '#+TBLFM: $1=$2*2' }
  )
end)
vim.cmd('silent! write')

-- 23e. `<Leader>osy` copies the subtree into the register it was typed
-- with, `<Leader>osd` cuts it, and `<Leader>osp` pastes the register as a
-- subtree at the level of the headlines around.
local clipboard = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '* A', '** B', 'text', '** C' }, clipboard)
vim.cmd.edit(clipboard)
wait('the server for the subtree clipboard', function()
  return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) == 1
end)
vim.api.nvim_win_set_cursor(0, { 2, 0 })
press('"a<Leader>osy')
wait('the subtree in register a', function()
  return vim.fn.getreg('a') == '** B\ntext\n'
end)
eq(vim.fn.getregtype('a'), 'V', 'by lines')
press('<Leader>osd')
wait('the subtree cut', function()
  return vim.deep_equal(vim.api.nvim_buf_get_lines(0, 0, -1, false), { '* A', '** C' })
end)
eq(vim.fn.getreg('"'), '** B\ntext\n', 'what was cut is in the unnamed register')
vim.fn.setreg('"', '* X\n', 'l')
vim.api.nvim_win_set_cursor(0, { 1, 0 })
press('<Leader>osp')
wait('the register pasted as a subtree', function()
  return vim.deep_equal(vim.api.nvim_buf_get_lines(0, 0, -1, false), { '* X', '* A', '** C' })
end)
vim.cmd('silent! write')

-- 23f. `<Leader>o^` sorts the children of the entry by the key typed,
-- and the cursor goes to the parent.
local sorting = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '* Parent', '** b', '** C', 'text', '** a' }, sorting)
vim.cmd.edit(sorting)
wait('the server for sorting', function()
  return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) == 1
end)
local sort_prompt
local before_sort = plugin.read_key
plugin.read_key = function(prompt)
  sort_prompt = prompt
  return 'a'
end
vim.api.nvim_win_set_cursor(0, { 1, 3 })
press('<Leader>o^')
wait('the children sorted', function()
  return vim.deep_equal(vim.api.nvim_buf_get_lines(0, 0, -1, false), { '* Parent', '** a', '** b', '** C', 'text' })
end)
eq(sort_prompt, 'Sort children', 'the children of the entry the cursor is in')
eq(vim.api.nvim_win_get_cursor(0), { 1, 0 }, 'the cursor on the parent')
plugin.read_key = before_sort
vim.cmd('silent! write')

-- 23g. `<Leader>o/` makes a sparse tree: everything folded but the
-- matches, which are highlighted until the text changes.
local sparse_file = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '* A', 'an apple', '* B :work:', 'nothing', '** C', 'Apple pie', '* D', 'none' }, sparse_file)
vim.cmd.edit(sparse_file)
wait('the server and folds for the sparse tree', function()
  return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) == 1 and vim.fn.foldlevel(2) > 0
end)
local before_sparse, typed = plugin.read_key, vim.ui.input
plugin.read_key = function()
  return 'r'
end
vim.ui.input = function(_, on_answer)
  on_answer('apple')
end
press('<Leader>o/')
local sparse_ns = vim.api.nvim_get_namespaces()['org_lsp_sparse']
wait('the matches highlighted', function()
  return sparse_ns and #vim.api.nvim_buf_get_extmarks(0, sparse_ns, 0, -1, {}) == 2
end)
eq({ vim.fn.foldclosed(2), vim.fn.foldclosed(6), vim.fn.foldclosed(4), vim.fn.foldclosed(8) }, { -1, -1, -1, 7 },
  'the matches and the headlines above them shown, the rest folded')
plugin.read_key, vim.ui.input = before_sparse, typed
vim.api.nvim_buf_set_lines(0, 7, 8, false, { 'changed' })
wait('the highlights gone with the change', function()
  return #vim.api.nvim_buf_get_extmarks(0, sparse_ns, 0, -1, {}) == 0
end)
-- A sparse tree by tags keeps its highlights through changes, as
-- `org-scan-tags` does, until `C-c C-c` takes them away.
plugin.read_key = function()
  return 'm'
end
vim.ui.input = function(_, on_answer)
  on_answer('work')
end
press('<Leader>o/')
wait('the tagged headlines highlighted', function()
  return #vim.api.nvim_buf_get_extmarks(0, sparse_ns, 0, -1, {}) == 2
end)
plugin.read_key, vim.ui.input = before_sparse, typed
vim.api.nvim_buf_set_lines(0, 7, 8, false, { 'changed again' })
vim.wait(300)
eq(#vim.api.nvim_buf_get_extmarks(0, sparse_ns, 0, -1, {}), 2, 'the highlights kept through the change')
press('<C-Space>')
wait('the highlights taken away by C-c C-c', function()
  return #vim.api.nvim_buf_get_extmarks(0, sparse_ns, 0, -1, {}) == 0
end)
eq(vim.api.nvim_buf_get_lines(0, 2, 3, false)[1], '* B :work:', 'C-c C-c changed nothing')
vim.cmd('normal! zR')
vim.cmd('silent! write')

-- 23h. `<Leader>oR` (`org-reveal`) shows the cursor's context: the folds
-- around it opened, the others left as they are.
vim.cmd('normal! zM')
eq(plugin.closed_folds(), { { 0, 1 }, { 2, 5 }, { 6, 7 } }, 'the closed folds, for exporting what is visible')
vim.api.nvim_win_set_cursor(0, { 6, 0 })
press('<Leader>oR')
wait('the context of the cursor shown', function()
  return vim.fn.foldclosed(6) == -1
end)
eq({ vim.fn.foldclosed(5), vim.fn.foldclosed(2), vim.fn.foldclosed(8) }, { -1, 1, 7 },
  'the entry and its parent shown, the other subtrees still folded')
vim.cmd('normal! zR')

-- 23i. A subtree yanked at the start of a line is folded once the editor
-- has it (`org-yank-folded-subtrees`); C-k on its folded headline kills
-- what the fold hides (`kill-line`).
local yank_file = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '* A', 'a body', '* B' }, yank_file)
vim.cmd.edit(yank_file)
wait('the server and folds of the file to yank into', function()
  return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) == 1 and vim.fn.foldlevel(2) > 0
end)
vim.fn.setreg('"', { '* N', 'new body', '** M', 'more' }, 'l')
vim.api.nvim_win_set_cursor(0, { 3, 0 })
plugin.run('org.yank')
wait('the yanked subtree folded', function()
  return vim.fn.foldclosed(3) == 3 and vim.fn.foldclosedend(3) == 6
end)
eq(vim.api.nvim_buf_get_lines(0, 0, -1, false), { '* A', 'a body', '* N', 'new body', '** M', 'more', '* B' },
  'the subtree yanked as it is')
eq(vim.api.nvim_win_get_cursor(0), { 7, 0 }, 'the cursor on the line after it')
vim.cmd('5foldopen')
eq({ vim.fn.foldclosed(3), vim.fn.foldclosed(5) }, { -1, 5 }, 'its child folded too')
vim.cmd('normal! zM')
vim.api.nvim_win_set_cursor(0, { 3, 0 })
plugin.run('org.kill.line')
wait('the folded subtree killed', function()
  return vim.api.nvim_buf_line_count(0) == 4
end)
eq(vim.api.nvim_buf_get_lines(0, 0, -1, false), { '* A', 'a body', '', '* B' }, 'C-k kills what the fold hides')
eq(vim.fn.getreg('"'), '* N\nnew body\n** M\nmore', 'the kill in the register')
vim.cmd('silent! write')

-- 23c. Archived subtrees stay closed when TAB and S-TAB open what is
-- around them (`org-cycle-hide-archived-subtrees`).
local with_archived = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '* Project', 'Body', '** Old :ARCHIVE:', 'old body', '** New', 'new body' }, with_archived)
vim.cmd.edit(with_archived)
wait('folds of the file with an archived subtree', function()
  return vim.fn.foldlevel(4) > 1
end)
vim.api.nvim_win_set_cursor(0, { 1, 0 })
press('<Tab>')
eq(vim.fn.foldclosed(1), 1, 'TAB folds the subtree')
press('<Tab>')
press('<Tab>')
eq({ vim.fn.foldclosed(3), vim.fn.foldclosed(5) }, { 3, -1 }, 'all of it shown but the archived subtree')
press('<S-Tab>')
press('<S-Tab>')
eq({ vim.fn.foldclosed(1), vim.fn.foldclosed(3), vim.fn.foldclosed(5) }, { -1, 3, -1 }, 'S-TAB shows all but it too')

-- 23d. TAB on a new, empty headline changes its level
-- (`org-cycle-level-after-item/entry-creation`); showing a headline's
-- children leaves its lists open (`org-cycle-include-plain-lists`).
local fresh = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '* A', '** ', '* L', '- a', '  more', '- b' }, fresh)
vim.cmd.edit(fresh)
wait('folds of the file with a new headline', function()
  return vim.fn.foldlevel(4) > 1
end)
vim.api.nvim_win_set_cursor(0, { 2, 2 })
press('<Tab>')
wait('the new headline promoted', function()
  return line(2) == '* '
end)
vim.api.nvim_win_set_cursor(0, { 3, 0 })
press('<Tab>')
eq(vim.fn.foldclosed(3), 3, 'TAB folds the headline with the list')
press('<Tab>')
eq({ vim.fn.foldclosed(3), vim.fn.foldclosed(4) }, { -1, -1 }, 'its children shown, the list open')

-- 24. `<Leader>o$` archives the subtree to the archive file, which is
-- written as Emacs saves it, and `<Leader>oA` tags a subtree as archived.
-- `org.archive.done` asks about each subtree without open TODO items.
local archived = vim.fn.tempname() .. '.org'
vim.fn.writefile({ 'Intro', '* DONE Old', 'Notes.', '* DONE Older', '* TODO New' }, archived)
vim.cmd.edit(archived)
wait('the server to attach to the file to archive in', function()
  return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) == 1
end)
vim.api.nvim_win_set_cursor(0, { 2, 0 })
press('<Leader>o$')
wait('the subtree archived', function()
  vim.api.nvim_feedkeys('', 'x', false)
  return line(2) == '* DONE Older'
end)
local archive_lines = vim.fn.readfile(archived .. '_archive')
check(vim.tbl_contains(archive_lines, '* DONE Old') and vim.tbl_contains(archive_lines, ':ARCHIVE_CATEGORY: ' .. vim.fn.fnamemodify(archived, ':t:r')),
  'the archive file has the subtree and where it came from:\n' .. table.concat(archive_lines, '\n'))
vim.api.nvim_win_set_cursor(0, { 3, 0 })
press('<Leader>oA')
wait('the ARCHIVE tag', function()
  vim.api.nvim_feedkeys('', 'x', false)
  return line(3):match(' :ARCHIVE:$') ~= nil
end)
press('<Leader>oA')
wait('the ARCHIVE tag gone', function()
  vim.api.nvim_feedkeys('', 'x', false)
  return line(3) == '* TODO New'
end)
local asked_about = {}
plugin.read_key = function(prompt)
  table.insert(asked_about, prompt)
  return 'y'
end
vim.api.nvim_win_set_cursor(0, { 1, 0 })
plugin.run('org.archive.done')
wait('the answered subtree archived', function()
  vim.api.nvim_feedkeys('', 'x', false)
  return #vim.api.nvim_buf_get_lines(0, 0, -1, false) == 2
end)
plugin.read_key = read_key
eq(vim.api.nvim_buf_get_lines(0, 0, -1, false), { 'Intro', '* TODO New' }, 'the subtree said yes to went')
eq(asked_about, { 'Move subtree to archive? (no open TODO items)' }, 'one question, for the one subtree left')

-- 25. LSP range formatting (`textDocument/rangeFormatting`), as
-- `vim.lsp.buf.format()` asks for it with a range or in Visual mode: the
-- tables with a line in the range are aligned and its headlines' tags go
-- to their column; what is outside the range stays.
local ranged = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '* A :x:', '| a | bbb |', '|cc|d|', '* B :y:', '|e|f|' }, ranged)
vim.cmd.edit(ranged)
wait('the server to attach to the file to format', function()
  return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) == 1
end)
vim.lsp.buf.format({ range = { start = { 2, 0 }, ['end'] = { 3, 0 } } })
eq(vim.api.nvim_buf_get_lines(0, 0, -1, false), { '* A :x:', '| a  | bbb |', '| cc | d   |', '* B :y:', '|e|f|' },
  'the table in the range aligned, the rest as it was')
vim.api.nvim_win_set_cursor(0, { 4, 0 })
vim.cmd('normal! Vj')
vim.lsp.buf.format()
vim.cmd('normal! \27')
eq(vim.api.nvim_buf_get_lines(0, 3, 5, false), { tagged('* B', ':y:'), '| e | f |' }, 'the selected lines formatted')
eq(line(1), '* A :x:', 'the headline before the selection as it was')

-- 16b. Source blocks show their code in its language's colors, where the
-- server says the code is (`org-lsp/codeBlocks`): with the tree-sitter
-- parser of the language, or the syntax file of a language without one,
-- in regions of the buffer's own syntax; no other buffer is made.
local src = require('org-lsp.src')
-- `bash`, the server's name for `sh`, read by the Lua parser: the name
-- the server gives is the one looked up.
vim.treesitter.language.register('lua', 'bash')
local added_ok, added = pcall(vim.treesitter.language.add, 'python')
check(not (added_ok and added), 'no tree-sitter parser for Python here')
check(#vim.api.nvim_get_runtime_file('syntax/python.vim', false) > 0, 'a syntax file for Python')
local blocks_file = vim.fn.tempname() .. '.org'
vim.fn.writefile({
  '* Code', -- 1
  '#+begin_src lua', -- 2
  'local x = 1', -- 3
  '#+end_src', -- 4
  '#+begin_export lua', -- 5
  'return 2', -- 6
  '#+end_export', -- 7
  'Inline src_lua[:results none]{local y = 2} here.', -- 8
  '#+begin_src emacs-lisp', -- 9
  '(defun f () "doc")', -- 10
  '#+end_src', -- 11
  '#+begin_example', -- 12
  '#+begin_src lua', -- 13
  'local w = 4', -- 14
  '#+end_src', -- 15
  '#+end_example', -- 16
  '#+begin_src sh', -- 17
  'local z = 3', -- 18
  '#+end_src', -- 19
  '#+begin_src python', -- 20
  'def f(): pass', -- 21
  '#+end_src', -- 22
  'And src_python{import os} too.', -- 23
}, blocks_file)
vim.cmd.edit(blocks_file)
local code_buf = vim.api.nvim_get_current_buf()
local buffers = #vim.api.nvim_list_bufs()
wait('the server to attach to the file with code', function()
  return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) == 1
end)
--- Whether the colors are those of the buffer's text as it is now.
local function current()
  local last = src.blocks[code_buf]
  return last and last.version == vim.lsp.util.buf_versions[code_buf]
end
wait('the code blocks', current)
local function groups(row)
  local found = {}
  for _, mark in ipairs(vim.api.nvim_buf_get_extmarks(code_buf, src.namespace, { row, 0 }, { row, -1 }, { details = true })) do
    found[#found + 1] = mark[3] .. ':' .. mark[4].hl_group
  end
  return table.concat(found, ' ')
end
--- The syntax groups at a line and column (from 1).
local function syntax(lnum, col)
  return table.concat(vim.tbl_map(function(id)
    return vim.fn.synIDattr(id, 'name')
  end, vim.fn.synstack(lnum, col)), ' ')
end
local languages = {}
for _, block in ipairs(src.blocks[code_buf].blocks) do
  languages[#languages + 1] = block.kind .. ':' .. block.name .. '>' .. block.language
end
eq(languages, {
  'src:lua>lua',
  'export:lua>lua',
  'inline:lua>lua',
  'src:emacs-lisp>elisp',
  'src:sh>bash',
  'src:python>python',
  'inline:python>python',
}, 'the blocks the server found, with the editor\'s names of their languages, none in the example block')
check(groups(2):find('0:@keyword.lua', 1, true), '`local` in the colors of Lua: ' .. groups(2))
check(groups(5):find('0:@keyword', 1, true), 'an export block in its language: ' .. groups(5))
check(groups(7):find('30:@keyword.lua', 1, true), 'inline code in its language: ' .. groups(7))
eq(tonumber(groups(7):match("^(%d+):")), 30, "nothing colored before the braces: " .. groups(7))
eq(groups(13), '', 'a source block in an example block is no block: ' .. groups(13))
check(groups(17):find('0:@keyword.lua', 1, true), '`sh` colored by the parser of `bash`: ' .. groups(17))
eq(groups(20), '', 'Python has no parser: no extmarks')
check(syntax(21, 1):find('pythonStatement', 1, true), 'Python in its syntax file: ' .. syntax(21, 1))
check(syntax(23, 17):find('pythonInclude', 1, true), 'inline Python in its syntax file: ' .. syntax(23, 17))
check(not syntax(23, 5):find('python', 1, true), 'the text around inline code not in Python\'s syntax: ' .. syntax(23, 5))
check(not syntax(20, 3):find('python', 1, true), 'the line of `#+begin_src` not in Python\'s syntax: ' .. syntax(20, 3))
check(syntax(10, 2):find('lispDecl', 1, true), 'Emacs Lisp, which has no tree-sitter parser, in Vim\'s syntax: ' .. syntax(10, 2))
wait('the Org text around the code in the server\'s colors', function()
  return #vim.inspect_pos(code_buf, 0, 2).semantic_tokens > 0
end)
local pos = vim.inspect_pos(code_buf, 20, 0)
check(#pos.syntax > 0 and #pos.semantic_tokens == 0, 'the code in its syntax, no Org token over it')
eq(#vim.api.nvim_list_bufs(), buffers, 'no buffer made for the colors')
-- Within the regions of the plugin's syntax for Org, which take whole
-- blocks: the code in its language.
check(syntax(21, 1):find('orgSyntaxRawBlock orgLspSrcCode_python', 1, true), 'Python within the block of the syntax for Org: ' .. syntax(21, 1))
check(syntax(10, 2):find('orgSyntaxRawBlock orgLspSrcCode_lisp', 1, true), 'Emacs Lisp within the block of the syntax for Org: ' .. syntax(10, 2))
-- And after the buffer's syntax is set again, which forgets the regions.
vim.api.nvim_buf_call(code_buf, function()
  vim.bo.syntax = 'org'
end)
src.reapply(code_buf)
check(syntax(21, 1):find('pythonStatement', 1, true), 'Python in its syntax file again: ' .. syntax(21, 1))

-- An edit that moves a block: the region and the colors follow it.
vim.api.nvim_buf_set_lines(code_buf, 0, 0, false, { 'Moved down.' })
wait('the blocks of the edited text', current)
check(syntax(22, 1):find('pythonStatement', 1, true), 'the region moved with the code: ' .. syntax(22, 1))
check(not syntax(21, 1):find('python', 1, true), 'the line now at the old place in no region of Python: ' .. syntax(21, 1))
check(groups(3):find('0:@keyword.lua', 1, true), 'the Lua code moved with its colors: ' .. groups(3))
-- An edit that changes the code of a block, and one that removes one.
vim.api.nvim_buf_set_lines(code_buf, 3, 4, false, { 'x = 1' })
wait('the blocks of the changed code', current)
check(not groups(3):find('@keyword', 1, true), 'the changed code colored again: ' .. groups(3))
vim.api.nvim_buf_set_lines(code_buf, 17, 20, false, {})
wait('the blocks without the `sh` block', current)
eq(#src.blocks[code_buf].blocks, 6, 'one block fewer')
local local_rows = {}
for row = 0, vim.api.nvim_buf_line_count(code_buf) - 1 do
  if groups(row):find('@keyword.lua', 1, true) then
    local_rows[#local_rows + 1] = row
  end
end
eq(local_rows, { 8 }, 'only the inline code has `local` left: no colors of the removed block')
check(syntax(19, 1):find('pythonStatement', 1, true), 'Python where it moved: ' .. syntax(19, 1))
-- And an edit that adds one.
vim.api.nvim_buf_set_lines(code_buf, -1, -1, false, { '#+begin_src lua', 'local v = 5', '#+end_src' })
wait('the blocks with the new one', current)
local last_row = vim.api.nvim_buf_line_count(code_buf) - 2
check(groups(last_row):find('0:@keyword.lua', 1, true), 'a new block colored: ' .. groups(last_row))
-- Blocks for older text than the buffer has are not shown.
local before = vim.deepcopy(src.blocks[code_buf])
src.apply({
  uri = uri_lib.from_buf(code_buf),
  version = vim.lsp.util.buf_versions[code_buf] - 1,
  blocks = {},
}, 'utf-16')
eq(src.blocks[code_buf], before, 'stale blocks ignored')
check(groups(last_row):find('0:@keyword.lua', 1, true), 'the colors kept')
eq(#vim.api.nvim_list_bufs(), buffers, 'still no buffer made for the colors')

-- `src_highlight` off: no colors and no regions.
require('org-lsp').config.src_highlight = false
vim.api.nvim_buf_set_lines(code_buf, 0, 1, false, {})
wait('the colors gone', function()
  return #vim.api.nvim_buf_get_extmarks(code_buf, src.namespace, 0, -1, {}) == 0 and src.blocks[code_buf] == nil
end)
check(not syntax(18, 1):find('python', 1, true), 'no Python region with `src_highlight` off: ' .. syntax(18, 1))
require('org-lsp').config.src_highlight = true

local code = vim.fn.tempname() .. '.org'
vim.fn.writefile({
  '* Code',
  '#+begin_src lua',
  'local x = 1',
  '#+end_src',
  '',
  'See [[*Code]].',
}, code)
vim.cmd.edit(code)
wait('the server to attach to the file with a link', function()
  return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) == 1
end)

-- 16c. `<Leader>oo` (`org-open-at-point`) follows the link at the cursor.
vim.api.nvim_win_set_cursor(0, { 6, 8 })
press('<Leader>oo')
wait('the cursor on the headline the link names', function()
  return vim.api.nvim_win_get_cursor(0)[1] == 1
end)

-- 16d. `<Leader>ona` (`org-add-note`) takes the note in a buffer of its
-- own, and writes it in the entry.
press('<Leader>ona')
wait('the note buffer', function()
  return vim.fs.basename(vim.api.nvim_buf_get_name(0)) == 'CAPTURE-Note.org'
end)
eq(line(1), '# Insert note for this entry.', 'what the note is for')
vim.api.nvim_buf_set_lines(0, 2, 3, false, { 'Looked at it' })
vim.cmd('stopinsert')
press('<C-c>')
wait('the note in the entry', function()
  local lines = vim.fn.readfile(code)
  local buffer = vim.fn.bufnr(code)
  if buffer ~= -1 then
    lines = vim.api.nvim_buf_get_lines(buffer, 0, -1, false)
  end
  return lines[3] == '  Looked at it'
end)

-- 16b. `disable_all`: only the keys given are set, none of the defaults;
-- `prefix`: the default keys start with it in place of `<Leader>o`.
require('org-lsp').setup({ mappings = { disable_all = true, org = { ['org.todo'] = '<C-t>' } } })
local own_keys = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '* TODO own' }, own_keys)
vim.cmd.edit(own_keys)
wait('the server to attach to a file with only its own keys', function()
  return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) == 1
end)
eq(vim.fn.maparg('<C-t>', 'n', false, true).desc, 'Change the TODO state', 'a key given is set')
eq(
  { vim.fn.maparg('cit', 'n'), vim.fn.maparg('gt', 'n'), vim.fn.maparg('cir', 'n'), vim.fn.maparg('<Tab>', 'n'), vim.fn.maparg('<Leader>ois', 'n') },
  { '', '', '', '', '' },
  'no default keys in Org files'
)
eq(vim.fn.maparg('<Leader>oa', 'n'), '', 'no default global keys')
require('org-lsp').setup({ mappings = { disable_all = false, prefix = '<Leader>r' } })
local prefixed = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '* TODO prefixed' }, prefixed)
vim.cmd.edit(prefixed)
wait('the server to attach to a file with prefixed keys', function()
  return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) == 1
end)
eq(vim.fn.maparg('<Leader>ra', 'n', false, true).desc, 'Agenda commands', 'the global keys start with the prefix')
eq(vim.fn.maparg('<Leader>ris', 'n', false, true).buffer, 1, 'the keys of Org files start with the prefix')
eq({ vim.fn.maparg('<Leader>oa', 'n'), vim.fn.maparg('<Leader>ois', 'n') }, { '', '' }, 'not with <Leader>o')
eq(vim.fn.maparg('<C-t>', 'n', false, true).buffer, 1, 'a key given stays as it is')
eq(vim.fn.maparg('<Tab>', 'n', false, true).buffer, 1, 'keys of other shapes stay')
require('org-lsp').setup({ mappings = { prefix = '<Leader>o' } })

-- 17. `false` for a scope sets none of its keys, the plugin's own included.
require('org-lsp').setup({ mappings = { org = false } })
local bare = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '* TODO bare' }, bare)
vim.cmd.edit(bare)
wait('the server to attach to a file without keys', function()
  return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) == 1
end)
eq({ vim.fn.maparg('gt', 'n'), vim.fn.maparg('cir', 'n'), vim.fn.maparg('<Tab>', 'n') }, { '', '', '' }, 'no keys in Org files')
eq(vim.fn.maparg('<Leader>oa', 'n', false, true).buffer, 0, 'global keys stay')

-- 30. An edit of the server's (a checkbox toggled) goes to the server at
-- once, and the highlighting stays until the new arrives: dropping it
-- first makes a long list flicker.
local boxes = vim.fn.tempname() .. '.org'
vim.fn.writefile({ '* Tasks [0/2]', '- [ ] one', '- [ ] two' }, boxes)
vim.cmd.edit(boxes)
local boxes_buf = vim.api.nvim_get_current_buf()
wait('tokens of the list', function()
  local tokens = vim.lsp.semantic_tokens.get_at_pos(boxes_buf, 0, 0)
  return tokens ~= nil and #tokens > 0
end)
local force_refresh = vim.lsp.semantic_tokens.force_refresh
local dropped = 0
vim.lsp.semantic_tokens.force_refresh = function(...)
  dropped = dropped + 1
  return force_refresh(...)
end
vim.api.nvim_win_set_cursor(0, { 2, 0 })
vim.cmd('Org checkbox toggle')
wait('the box checked', function()
  return line(2) == '- [X] one'
end)
vim.lsp.semantic_tokens.force_refresh = force_refresh
eq(dropped, 0, 'the highlighting is kept while the new is on its way')
-- The server has the change before the next key: the cookie counts the box.
vim.api.nvim_win_set_cursor(0, { 3, 0 })
vim.cmd('Org checkbox toggle')
wait('both boxes counted', function()
  return line(1) == '* Tasks [2/2]'
end)

-- The calendar takes lines from the window it was asked from, which
-- Neovim scrolls then, and again when it closes; the line it starts with
-- is the same after the date went in above the cursor, as in Emacs.
local long_lines = { '#+TITLE: Long' }
for i = 1, 79 do
  table.insert(long_lines, i % 4 == 1 and ('* TODO Heading ' .. i) or ('text ' .. i))
end
local long = vim.fn.tempname() .. '.org'
vim.fn.writefile(long_lines, long)
-- One window, whatever an earlier step left open, for the lines it shows.
vim.cmd('silent! only')
vim.cmd.edit(long)
wait('the server to attach to the long file', function()
  return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) == 1
end)
local function date_prompt()
  for _, win in ipairs(vim.api.nvim_list_wins()) do
    if vim.bo[vim.api.nvim_win_get_buf(win)].filetype == 'org-date' then
      return win
    end
  end
end
vim.cmd('normal! gg')
vim.api.nvim_win_set_cursor(0, { 20, 0 })
vim.cmd('redraw')
eq(vim.fn.line('w0'), 1, 'the long file from its start')
-- The keys of Org files are off since 17.
vim.cmd('Org schedule')
wait('the calendar from the long file', function()
  vim.api.nvim_feedkeys('', 'x', false)
  return date_prompt() ~= nil
end)
vim.cmd('redraw')
press('<CR>')
wait('the calendar to close in the long file', function()
  vim.api.nvim_feedkeys('', 'x', false)
  return date_prompt() == nil and line(19) == 'SCHEDULED: ' .. line(19):sub(12)
end)
vim.cmd('redraw')
eq(vim.api.nvim_win_get_cursor(0), { 21, 0 }, 'the cursor on its line, a line further down')
eq(vim.fn.line('w0'), 1, 'and the window still starting with the first line')
-- The file was changed where it was asked from: it stays unsaved, as in
-- Emacs (`auto_save` is for the files a command changes elsewhere).
check(vim.bo.modified, 'the file is not saved after a date went in')
-- With 'scrolloff', which moves the cursor of a window that is scrolled:
-- the cursor stays on its text and the window on its lines all the same,
-- and the calendar shows whole.
vim.o.scrolloff = 8
vim.api.nvim_win_set_cursor(0, { 44, 2 })
vim.cmd('normal! zz')
local top = vim.fn.line('w0')
vim.cmd('Org schedule')
wait('the calendar with scrolloff', function()
  vim.api.nvim_feedkeys('', 'x', false)
  return date_prompt() ~= nil
end)
eq(vim.wo[date_prompt()].scrolloff, 0, 'no scrolloff in the calendar')
-- The calendar's tokens have their looks: the month above a month.
check(
  next(vim.api.nvim_get_hl(0, { name = '@lsp.type.calendarHeader.org-date', link = true })) ~= nil,
  "the calendar's tokens are linked to highlight groups"
)
vim.cmd('redraw')
press('<CR>')
wait('the calendar to close with scrolloff', function()
  vim.api.nvim_feedkeys('', 'x', false)
  return date_prompt() == nil and line(44):match('^SCHEDULED: ') ~= nil
end)
vim.cmd('redraw')
eq(vim.api.nvim_win_get_cursor(0), { 45, 2 }, 'with scrolloff, the cursor on its line, a line further down')
eq(vim.fn.line('w0'), top, 'with scrolloff, the window on its lines')
vim.o.scrolloff = 0
-- `calendar_win_mode` 'cursor': a floating window below the cursor.
require('org-lsp').config.calendar_win_mode = 'cursor'
vim.cmd('Org schedule')
wait('the calendar at the cursor', function()
  vim.api.nvim_feedkeys('', 'x', false)
  return date_prompt() ~= nil
end)
local float = vim.api.nvim_win_get_config(date_prompt())
eq({ float.relative, float.border ~= nil }, { 'editor', true }, 'a floating calendar with a border')
eq(float.height, vim.api.nvim_buf_line_count(vim.api.nvim_win_get_buf(date_prompt())), 'as high as its text')
local widest = 0
for _, text in ipairs(vim.api.nvim_buf_get_lines(vim.api.nvim_win_get_buf(date_prompt()), 0, -1, false)) do
  widest = math.max(widest, vim.fn.strdisplaywidth(text))
end
eq(float.width, widest + 2, 'two columns wider than its text')
press('q')
wait('the floating calendar to close', function()
  vim.api.nvim_feedkeys('', 'x', false)
  return date_prompt() == nil
end)
require('org-lsp').config.calendar_win_mode = 'bottom'

-- Moving about: the result carries the cursor (the Org keys are off since
-- 17, the command runs as `:Org heading next`).
vim.api.nvim_win_set_cursor(0, { 1, 0 })
vim.cmd('Org heading next')
wait('the cursor on the first heading', function()
  return vim.api.nvim_win_get_cursor(0)[1] == 2
end)
vim.cmd('Org heading forward')
wait('the cursor on the next heading of the same level', function()
  return vim.api.nvim_win_get_cursor(0)[1] == 6
end)

-- Keys of a key input show as Emacs names them: the export menu's options
-- are control keys.
eq(
  vim.tbl_map(require('org-lsp').key_name, { '\2', '\19', ' ', '\r', 'h' }),
  { 'C-b', 'C-s', 'SPC', 'RET', 'h' },
  'key names'
)

-- A command on a Visual selection works on it as Emacs's region: lines
-- selected become headings (`org-toggle-heading`, through Emacs), and
-- the headings selected are demoted together.
if vim.fn.executable('emacs') == 1 then
  local region = vim.fn.tempname() .. '.org'
  vim.fn.writefile({ 'one', 'two', 'three' }, region)
  vim.cmd.edit(region)
  wait('the server to attach to the region file', function()
    return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) == 1
  end)
  vim.api.nvim_win_set_cursor(0, { 1, 0 })
  vim.api.nvim_feedkeys('Vj', 'nx', false)
  eq(require('org-lsp').selection(), { start = { 0, 0 }, ['end'] = { 2, 0 }, cursor_at_end = true }, 'whole lines')
  require('org-lsp').run('org.toggle.heading', { region = true })
  eq(vim.fn.mode(), 'n', 'out of Visual mode')
  wait('the lines selected made headings', function()
    return table.concat(vim.api.nvim_buf_get_lines(0, 0, -1, false), '|') == '* one|* two|three'
  end)
  -- Charwise, the cursor at its start: Emacs demotes the headlines from
  -- the start of the region on.
  vim.api.nvim_win_set_cursor(0, { 2, 2 })
  vim.api.nvim_feedkeys('vk0', 'nx', false)
  eq(require('org-lsp').selection(), { start = { 0, 0 }, ['end'] = { 1, 3 }, cursor_at_end = false }, 'characters')
  require('org-lsp').run('org.meta.right', { region = true })
  wait('both headings demoted', function()
    return table.concat(vim.api.nvim_buf_get_lines(0, 0, -1, false), '|') == '** one|** two|three'
  end)
end

-- Column view (`org-columns`, through Emacs): the headlines covered by
-- their columns, the header in the window bar; `l` picks the next column,
-- `n` its next allowed value; `q` takes the view away.
if vim.fn.executable('emacs') == 1 then
  -- Emacs's last edit above moves the cursor in its file a moment later.
  vim.wait(1000, function()
    return false
  end)
  local columned = vim.fn.tempname() .. '.org'
  vim.fn.writefile({ '#+COLUMNS: %25ITEM %TODO', '* Project', '** Task' }, columned)
  vim.cmd.edit(columned)
  wait('the server to attach to the columns file', function()
    return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) == 1
  end)
  local columns = require('org-lsp.columns')
  vim.api.nvim_win_set_cursor(0, { 1, 0 })
  require('org-lsp').run('org.columns')
  wait('column view', function()
    return columns.on(0)
  end)
  local ns = vim.api.nvim_get_namespaces().org_lsp_columns
  local function shown(row)
    local marks = vim.api.nvim_buf_get_extmarks(0, ns, { row, 0 }, { row, 0 }, { details = true })
    return marks[1] and table.concat(vim.tbl_map(function(chunk)
      return chunk[1]
    end, marks[1][4].virt_text), '') or ''
  end
  eq(vim.trim(shown(2)), '** Task                   |      |', 'the headline covered by its columns')
  check(vim.wo.winbar:find('ITEM                      | TODO |', 1, true) ~= nil, 'the header in the window bar')
  vim.api.nvim_win_set_cursor(0, { 3, 0 })
  press('l')
  eq(columns.column(0), 1, 'l picks the next column')
  press('n')
  wait('the next TODO state', function()
    return vim.api.nvim_buf_get_lines(0, 2, 3, false)[1] == '** TODO Task'
  end)
  wait('the view following it', function()
    return vim.trim(shown(2)) == '** Task                   | TODO |'
  end)
  press('q')
  wait('column view off', function()
    return not columns.on(0)
  end)
  eq(vim.api.nvim_buf_get_extmarks(0, ns, 0, -1, {}), {}, 'nothing covers the headlines')
  eq(vim.wo.winbar, '', 'the window bar as it was')

  -- In the agenda (`org-agenda-columns`): each entry's line covered by its
  -- columns; `q` gives the agenda its own keys back.
  require('org-lsp').run('org.agenda.todos')
  wait('the TODO list', function()
    return vim.bo.filetype == 'org-agenda' and vim.fn.search('TODO Task$', 'nw') > 0
  end)
  local agenda = vim.api.nvim_get_current_buf()
  local task = vim.fn.search('TODO Task$', 'nw')
  local quit = vim.fn.maparg('q', 'n', false, true).desc
  vim.api.nvim_win_set_cursor(0, { task, 0 })
  require('org-lsp').run('org.agenda.columns')
  wait('column view in the agenda', function()
    return columns.on(agenda)
  end)
  wait('the entry covered by its columns', function()
    return vim.trim(shown(task - 1)):find('^Task%s+| TODO |') ~= nil
  end)
  press('q')
  wait('column view off in the agenda', function()
    return not columns.on(agenda)
  end)
  eq(vim.fn.maparg('q', 'n', false, true).desc, quit, 'the agenda keys again')
end

-- org-roam: `org.roam.node.find` asks for a node by its title and visits
-- it; `org.roam.node.insert` with a title no node has captures a new node
-- into a file of its own, and links to it once the capture is finished.
do
  vim.fn.mkdir(roam_dir, 'p')
  vim.fn.writefile({ ':PROPERTIES:', ':ID:       roam-a', ':END:', '#+title: Roam note', '', 'Text.' }, roam_dir .. '/note.org')
  local index = roam_dir .. '/index.org'
  vim.fn.writefile({ ':PROPERTIES:', ':ID:       index-id', ':END:', '#+title: Index', '' }, index)
  vim.cmd.edit(index)
  local asked, answer
  local input = vim.ui.input
  vim.ui.input = function(opts, on_confirm)
    asked = opts
    on_confirm(answer)
  end
  answer = 'Roam note'
  -- The keys of Org files are off since 17.
  require('org-lsp').run('org.roam.node.find')
  wait('the node visited', function()
    return vim.api.nvim_buf_get_name(0) == vim.fs.normalize(roam_dir .. '/note.org')
  end)
  eq(asked.prompt, 'Node: ', 'the prompt, as Emacs asks')
  eq(require('org-lsp').completions, { 'Index', 'Roam note' }, 'the nodes offered')
  vim.cmd.edit(index)
  vim.api.nvim_win_set_cursor(0, { 5, 0 })
  answer = 'Fresh idea'
  require('org-lsp').run('org.roam.node.insert')
  wait('the capture buffer', function()
    return vim.api.nvim_buf_get_name(0):find('CAPTURE%-%d+%-fresh_idea%.org$') ~= nil
  end)
  wait('the capture buffer marked', function()
    return vim.b.org_lsp_capture == true
  end)
  local id = vim.api.nvim_buf_get_lines(0, 1, 2, false)[1]:match('^:ID:%s+(%S+)$')
  check(id ~= nil, 'the new node has an ID')
  vim.api.nvim_buf_set_lines(0, 4, 5, false, { 'Body.' })
  require('org-lsp').run('org.capture.finish')
  wait('the link to the new node', function()
    return vim.api.nvim_buf_get_name(0) == vim.fs.normalize(index) and line(5) == ('[[id:%s][Fresh idea]]'):format(id)
  end)
  eq(vim.b.org_lsp_capture, false, 'an Org file is not a capture buffer')
  local written = vim.fn.glob(roam_dir .. '/*-fresh_idea.org')
  eq(vim.fn.readfile(written), { ':PROPERTIES:', ':ID:       ' .. id, ':END:', '#+title: Fresh idea', 'Body.' }, 'the new file')
  -- An alias of the node at the cursor, asked for, goes into its drawer.
  vim.cmd.edit(roam_dir .. '/note.org')
  vim.api.nvim_win_set_cursor(0, { 6, 0 })
  answer = 'Other name'
  require('org-lsp').run('org.roam.alias.add')
  wait('the alias', function()
    return line(3) == ':ROAM_ALIASES: "Other name"'
  end)
  eq(asked.prompt, 'Alias: ', 'asked as Emacs asks')
  -- The org-roam buffer beside the new node's file, the cursor staying
  -- there: its backlink from the index; the command again hides it.
  vim.cmd.edit(written)
  local here = vim.api.nvim_get_current_win()
  require('org-lsp').run('org.roam.buffer.toggle')
  local roam_win
  wait('the org-roam buffer', function()
    for _, win in ipairs(vim.api.nvim_list_wins()) do
      if vim.api.nvim_buf_get_name(vim.api.nvim_win_get_buf(win)):find('org%-roam%-buffer%.org$') then
        roam_win = win
        return true
      end
    end
  end)
  eq(vim.api.nvim_get_current_win(), here, 'the cursor stays in the file')
  local shown = vim.api.nvim_buf_get_lines(vim.api.nvim_win_get_buf(roam_win), 0, -1, false)
  eq({ shown[1], shown[3] }, { '#+title: Fresh idea', '* Backlinks (1)' }, 'its backlinks')
  -- Following the backlink there shows its file in the other window, the
  -- org-roam buffer staying beside it.
  vim.api.nvim_set_current_win(roam_win)
  vim.api.nvim_win_set_cursor(0, { 4, 3 })
  require('org-lsp').run('org.open')
  wait('the backlink followed in the other window', function()
    return vim.api.nvim_win_get_buf(here) == vim.fn.bufnr(vim.fs.normalize(index))
  end)
  check(vim.api.nvim_buf_get_name(vim.api.nvim_win_get_buf(roam_win)):find('org%-roam%-buffer%.org$') ~= nil, 'the org-roam buffer stays')
  vim.api.nvim_set_current_win(here)
  vim.cmd.edit(written)
  require('org-lsp').run('org.roam.buffer.toggle')
  wait('the org-roam buffer to go', function()
    return not vim.api.nvim_win_is_valid(roam_win)
  end)
  -- Completing a node in a link whose `]]` a closing pair typed, with
  -- Neovim's own completion: the link has one `]]`, and one `id:`.
  local links = roam_dir .. '/links.org'
  vim.fn.writefile({ '#+title: Links', '', 'See [[]]', 'See [[id:]]' }, links)
  vim.cmd.edit(links)
  wait('the server', function()
    return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) > 0
  end)
  vim.lsp.completion.enable(true, vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' })[1].id, 0)
  _G.org_lsp_pick = function(label)
    wait('the completions', function()
      return vim.fn.pumvisible() == 1
    end)
    for index, item in ipairs(vim.fn.complete_info({ 'items' }).items) do
      if item.word:find(label, 1, true) then
        vim.api.nvim_select_popupmenu_item(index - 1, true, true, {})
        return
      end
    end
  end
  for number, column in pairs({ [3] = 6, [4] = 9 }) do
    vim.api.nvim_win_set_cursor(0, { number, column })
    press("i<Cmd>lua vim.lsp.completion.get()<CR><Cmd>lua org_lsp_pick('][Index')<CR><Esc>")
    eq(line(number), 'See [[id:index-id][Index]]', 'the link completed in line ' .. number)
  end
  _G.org_lsp_pick = nil
  vim.ui.input = input
end

-- org-journal: a new entry in today's file, whose name has no extension
-- but which is an Org file all the same; yesterday's TODO comes along,
-- its text folded as org-journal folds it.
do
  vim.fn.mkdir(journal_dir, 'p')
  local yesterday = os.time() - 86400
  vim.fn.writefile(
    { os.date('* %A, %m/%d/%y', yesterday), '** 09:00 standup', '** TODO carried', 'a note' },
    journal_dir .. '/' .. os.date('%Y%m%d', yesterday)
  )
  require('org-lsp').run('org.journal.new.entry')
  local today = vim.fs.normalize(journal_dir .. '/' .. os.date('%Y%m%d'))
  wait("today's journal file", function()
    return vim.api.nvim_buf_get_name(0) == today
  end)
  eq(vim.bo.filetype, 'org', 'an Org file without the extension')
  wait('the server on it', function()
    return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) > 0
  end)
  eq(line(1), os.date('* %A, %m/%d/%y'), "today's date")
  eq({ line(2), line(3) }, { '** TODO carried', 'a note' }, 'the TODO carried over')
  check(line(4):match('^%*%* %d%d:%d%d $') ~= nil, 'the new entry: ' .. line(4))
  eq(vim.api.nvim_win_get_cursor(0), { 4, 8 }, 'the cursor after the time')
  wait('the carried TODO folded', function()
    return vim.fn.foldclosed(2) == 2
  end)
  eq(vim.fn.foldclosed(1), -1, "the date's headline open")
  require('org-lsp').run('org.journal.previous.entry')
  wait("yesterday's file", function()
    return vim.api.nvim_buf_get_name(0) == vim.fs.normalize(journal_dir .. '/' .. os.date('%Y%m%d', yesterday))
  end)
  eq(vim.api.nvim_buf_get_lines(0, 0, -1, false), { os.date('* %A, %m/%d/%y', yesterday), '** 09:00 standup' }, 'the TODO gone')

  -- A search: the string, then the first and the last day in the
  -- calendar, which stays open from one to the other; the results link
  -- to their lines.
  local input = vim.ui.input
  vim.ui.input = function(_, on_confirm)
    on_confirm('carried')
  end
  require('org-lsp').run('org.journal.search')
  wait('the calendar for the first day', function()
    vim.api.nvim_feedkeys('', 'x', false)
    return date_prompt() ~= nil
  end)
  vim.ui.input = input
  local function prompt_line()
    local lines = vim.api.nvim_buf_get_lines(vim.api.nvim_win_get_buf(date_prompt()), 0, -1, false)
    return lines[#lines]
  end
  check(prompt_line():match('^Enter the search start Date%+time') ~= nil, 'the first question: ' .. prompt_line())
  press('<CR>')
  wait('the calendar for the last day', function()
    vim.api.nvim_feedkeys('', 'x', false)
    return date_prompt() ~= nil and prompt_line():match('^Enter the search end') ~= nil
  end)
  press('<CR>')
  wait('the results', function()
    vim.api.nvim_feedkeys('', 'x', false)
    return vim.api.nvim_buf_get_name(0):match('org%-journal%-search%.org$') ~= nil
  end)
  check(date_prompt() == nil, 'the calendar closed')
  eq(line(1):match('^Search results for "carried" between '), 'Search results for "carried" between ', 'the title')
  eq(line(3), ('[[file:%s::2][%s]]  ** TODO carried'):format(today, os.date('%A, %m/%d/%y')), 'the result')
end

-- A 'conceallevel' of the user's own (a `FileType` autocommand's) stays.
do
  local group = vim.api.nvim_create_augroup('org_lsp_test_conceal', { clear = true })
  vim.api.nvim_create_autocmd('FileType', { group = group, pattern = 'org', command = 'setlocal conceallevel=1' })
  local own = vim.fn.tempname() .. '.org'
  vim.fn.writefile({ '* A [[https://example.org][link]]' }, own)
  vim.cmd.edit(own)
  wait('the server on the file', function()
    return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) > 0
  end)
  vim.wait(200)
  eq(vim.wo.conceallevel, 1, "the user's conceallevel")
  vim.api.nvim_del_augroup_by_id(group)
end

-- TAB at the end of a new, empty headline cycles its level, again and
-- again (`org-cycle-level`), from the blank the cursor is on.
do
  local new = vim.fn.tempname() .. '.org'
  vim.fn.writefile({ '* A', '** ' }, new)
  vim.cmd.edit(new)
  wait('the server on the new headline', function()
    return #vim.lsp.get_clients({ bufnr = 0, name = 'org_lsp' }) > 0
  end)
  vim.api.nvim_win_set_cursor(0, { 2, 2 })
  -- (The keys of Org files are off by now: TAB's function.)
  require('org-lsp.folds').cycle()
  becomes(2, '* ', 'a level up')
  require('org-lsp.folds').cycle()
  becomes(2, '** ', 'and down again')
end

print(('ok: %d checks passed'):format(checks))
vim.cmd('qall!')
