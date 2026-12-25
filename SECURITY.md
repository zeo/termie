# Security policy

## Supported versions

termie is at `0.x`. Security fixes go into `main` and ship in the next release. Older versions are not patched.

## Reporting a vulnerability

Please don't open a public issue. On this repository, open the **Security** tab and choose **Report a vulnerability**, which sends a private report to the maintainers. Include what you found, its impact, and a repro if you have one. You'll get an acknowledgement, then a fix or an assessment as soon as practical.

## Scope

A way around any of these is a vulnerability:

- Each plugin runs as a separate process, confined by default in a Windows AppContainer or a Linux bubblewrap jail. The sensitive capabilities (`read_output`, `write_pty`, `network`) are off unless explicitly granted.
- The plugin JSON parser bounds its recursion depth, and the kitty-graphics scanner caps both the buffered escape sequence and the reassembled image size, so a hostile or garbled stream can't use up memory.
- termie refuses OSC 52 clipboard reads. Clipboard writes are disabled unless `osc52=true` is set in the config.
- OSC 7 accepts local absolute paths only. Remote authorities and Windows UNC paths are rejected, and terminal-provided paths are never probed for repository metadata.
