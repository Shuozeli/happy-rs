#!/bin/bash
# Fake interactive claude: records argv, writes a transcript, then exits or waits (FAKE_WAIT=1).
printf '%s\n' "$@" > "$FAKE_ARGV"
sid=""
prev=""
for a in "$@"; do
  if [ "$prev" = "--session-id" ] || [ "$prev" = "--resume" ]; then sid="$a"; fi
  prev="$a"
done
proj="$CLAUDE_CONFIG_DIR/projects/$(pwd | sed 's/[^a-zA-Z0-9-]/-/g')"
mkdir -p "$proj"
f="$proj/$sid.jsonl"
echo "{\"type\":\"user\",\"uuid\":\"u-$RANDOM-1\",\"sessionId\":\"$sid\",\"message\":{\"role\":\"user\",\"content\":\"typed locally\"}}" >> "$f"
echo "{\"type\":\"assistant\",\"uuid\":\"a-$RANDOM-2\",\"sessionId\":\"$sid\",\"message\":{\"role\":\"assistant\",\"model\":\"m\",\"content\":[{\"type\":\"text\",\"text\":\"local reply\"}]}}" >> "$f"
if [ -n "$FAKE_WAIT" ]; then trap 'exit 0' TERM; while true; do sleep 0.1; done; fi
exit 0
