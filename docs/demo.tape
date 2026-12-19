# Records docs/demo.gif with vhs (https://github.com/charmbracelet/vhs). From the repo root:
#   docker run --rm -v "$PWD":/vhs -v /path/to/static/grip:/usr/local/bin/grip:ro \
#     ghcr.io/charmbracelet/vhs docs/demo.tape
# Use the release binary (grip-x86_64-linux): it is static, so it runs inside the vhs image.

Output docs/demo.gif

Require grip

Set Shell "bash"
Set FontSize 16
Set Width 1100
Set Height 560
Set Padding 20
Set TypingSpeed 45ms

Hide
Type `cd "$(mktemp -d)" && printf 'lint:\n\tshellcheck scripts/*.sh\n\tjq . config.json\n' > Makefile && clear`
Enter
Show

Type "grip init"
Sleep 400ms
Enter
Sleep 1.5s

Type "grip suggest"
Sleep 400ms
Enter
Sleep 3.5s

Type "grip add jqlang/jq koalaman/shellcheck"
Sleep 400ms
Enter
Sleep 6s

Type "grip tree"
Sleep 400ms
Enter
Sleep 3s

Type "grip run jq --version"
Sleep 400ms
Enter
Sleep 2.5s
