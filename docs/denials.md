# What the count of refused calls covers

The digest's `permission denied` line and a row's `permission_denials` count
the tool calls the harness's permission gate refused. For maki the number is
a lower bound, as this page explains. What to do about a refusal is in
`hrafnar man failures`.

## Refused calls on maki

Maki reports a refusal only in the text it hands the model, so `hrafnar`
counts the calls whose whole error reads as maki's refusal of that same tool,
and leaves out text that a command merely printed. That covers calls the
agent or a subagent made directly, calls inside maki's `batch`, and the call
whose refusal ended a `code_execution` script. The real number can be higher,
and no `permission denied` line doesn't prove nothing was refused. These can
be missed:

- a refusal a script caught, raised again or only printed, any refused call
  beside the one that ended the script, and one whose error maki cut short
  or replaced with a timeout notice
- every refusal in a batch where other output reads like the batch's own
  section headers, summary or failure marks
- a refusal whose call can't be told, because the model provider gave
  several calls the same ID or `hrafnar` couldn't read the call
- a refusal by a maki plugin whose explanation runs over several lines, and
  a call a plugin stopped in its own words

The count doesn't say which permission gate refused, or when: an MCP server
or a maki plugin's tool that passes on or repeats a refusal naming that same
tool is counted.
