--- File URIs and buffers, through `vim.uri` where Neovim has it (0.14) and
--- the `vim.uri_*` functions it deprecates otherwise.
local uri = require('vim.uri')

return {
  --- The URI of buffer `bufnr`.
  ---@type fun(bufnr: integer): string
  from_buf = uri.from_buf or uri.uri_from_bufnr,
  --- The URI of file `path`.
  ---@type fun(path: string): string
  from_fname = uri.from_fname or uri.uri_from_fname,
  --- The buffer of `uri`, made (unloaded) if there is none.
  ---@type fun(uri: string): integer
  to_buf = uri.to_buf or uri.uri_to_bufnr,
  --- The file name of `uri`.
  ---@type fun(uri: string): string
  to_fname = uri.to_fname or uri.uri_to_fname,
}
