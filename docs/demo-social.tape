# A short demo for social media, sized to read on a phone: X shows a post's video about 310 pixels
# wide there, so the terminal is 47 columns of large text, and every line fits without wrapping.
# Record it from the repository's root with `vhs docs/demo-social.tape`, after building the demo app
# (`cargo build -p demo-app`). It writes target/demo-social.mp4, which stays out of the repository.

Output target/demo-social.mp4

Set Shell "bash"
Set FontSize 34
Set Width 1080
Set Height 1080
Set Padding 28
Set Framerate 30
Set Theme "Catppuccin Mocha"
Set TypingSpeed 30ms
Set CursorBlink false

Require bash

Hide
Type `source docs/demo-setup.sh && cd examples/demo-app && export PS1='$ ' && cargo() { shift; ../../target/debug/demo-app pry "$@"; } && clear`
Enter
Wait@60s /^\$ *$/
Show

Type "cargo pry"
Sleep 200ms
Enter
Sleep 1s

Type "const sam = await User.first()"
Enter
Sleep 300ms
Type "sam.displayName()"
Enter
Sleep 1s

Type "await db."
Tab
Sleep 1.6s
Type "bo"
Tab
Sleep 400ms
Type `.select("title","pages").get()`
Sleep 300ms
Enter
Sleep 3.5s
