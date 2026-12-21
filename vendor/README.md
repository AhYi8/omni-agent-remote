# Vendored downloads

`windows_mcp-0.9.1-py3-none-any.whl` is the unmodified Windows-MCP 0.9.1
wheel from PyPI (https://pypi.org/project/windows-mcp/), SHA-256
`2decd3274276211490c52042ec59b2bd35dd3bc9b43416dff304502df92b4d29`.
Windows-MCP is MIT-licensed, Copyright (c) 2025 JEOMON GEORGE; see
`LICENSE-windows-mcp.txt`.

The gateway serves this directory at `/downloads/<file>` so new PCs fetch
Windows-MCP from the owner's own deployment instead of PyPI. Its Python
dependencies are still resolved by uv from PyPI at install time.

`xterm.js` / `xterm.css` (@xterm/xterm 6.0.0) and `xterm-addon-fit.js`
(@xterm/addon-fit 0.11.0) are the unmodified npm dist files, vendored so
the admin terminal page never loads code from a CDN. xterm.js is
MIT-licensed; see `LICENSE-xterm.txt`.
