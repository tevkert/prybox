# The README's demo. Re-record it from the repository's root with `vhs docs/demo.tape`, after
# building the demo app (`cargo build -p demo-app`). docs/demo-setup.sh makes its sample data.

Output docs/demo.gif

Set Shell "bash"
Set FontSize 18
Set Width 1280
Set Height 560
Set Padding 24
Set Theme "Catppuccin Mocha"
Set TypingSpeed 40ms
Set CursorBlink false

Require bash

Hide
Type `source docs/demo-setup.sh && cd examples/demo-app && export PS1='$ ' && cargo() { shift; ../../target/debug/demo-app pry "$@"; } && clear`
Enter
Wait@60s /^\$ *$/
Show

Type "cargo pry"
Sleep 300ms
Enter
Sleep 1.2s

Type `const sam = await User.where("name", "like", "Sam%").first()`
Sleep 400ms
Enter
Sleep 600ms

Type "sam.displayName()"
Sleep 400ms
Enter
Sleep 1.2s

Type "await db."
Sleep 300ms
Tab
Sleep 1.5s
Type "bo"
Sleep 300ms
Tab
Sleep 600ms
Type `.where("pa`
Sleep 300ms
Tab
Sleep 600ms
Type `", ">", 300).orderBy("pages").select("title", "pages").get()`
Sleep 400ms
Enter
Sleep 2.5s

Type "/ro"
Sleep 300ms
Enter
Sleep 900ms

Type `await db.books.where("title", "Dune").delete()`
Sleep 400ms
Enter
Sleep 2s

Ctrl+D
Sleep 600ms

Type `cargo pry -e 'await Book.long().count()' --json`
Sleep 400ms
Enter
Sleep 2.5s
