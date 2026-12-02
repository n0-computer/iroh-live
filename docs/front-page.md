# Front page commands

The site's front page shows the block below in the CLI tab of its code
window. `site build` copies it in, so the commands there are checked like
every other `irl` command in the docs. This page is not in the table of
contents.

```sh
# Publish the camera and microphone. Prints a ticket.
irl publish

# On another machine, anywhere
irl watch <TICKET>

# No camera? Publish a test pattern
irl publish --test-source

# A call between two machines
irl call
irl call <TICKET>
```
