# A short demo for social media: 3:2, larger text, and video, so it reads on a phone. Record it from
# the repository's root with `vhs docs/demo-social.tape`, after building the demo app
# (`cargo build -p demo-app`). It writes target/demo-social.mp4, which stays out of the repository.

Output target/demo-social.mp4

Set Shell "bash"
Set FontSize 23
Set Width 1080
Set Height 720
Set Padding 28
Set Framerate 30
Set Theme "Catppuccin Mocha"
Set TypingSpeed 28ms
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
Sleep 900ms

Type "const sam = await User.first()"
Enter
Sleep 300ms
Type "sam.displayName()"
Enter
Sleep 900ms

Type "await db."
Tab
Sleep 1.3s
Type "bo"
Tab
Sleep 300ms
Type `.select("title", "pages").get()`
Sleep 200ms
Enter
Sleep 2s

Type "/ro"
Enter
Sleep 500ms
Type "await db.books.delete()"
Sleep 200ms
Enter
Sleep 1.6s

Ctrl+D
Sleep 300ms
Type `cargo pry -e 'await Book.count()' --json`
Sleep 200ms
Enter
Sleep 3s
