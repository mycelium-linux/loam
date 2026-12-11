# Steam managed Spore runbook

1. Confirm health and disk headroom:
   `free -h`, `df -h /`, `dpkg --print-foreign-architectures`.
2. Install/enable the official package:
   `sudo dpkg --add-architecture i386`
   `sudo apt-get update --error-on=any`
   `sudo apt-get install -y --no-install-recommends steam-installer`
3. Start the client with a display available:
   `steam-lifecycle-adapter.sh start -- -no-browser`
4. Operator logs in interactively in Valve's client and completes Steam Guard.
5. Check process/package/Proton truth:
   `steam-lifecycle-adapter.sh status --json`
   `steam-lifecycle-adapter.sh proton-status --json`
6. Stop only the process group this adapter started:
   `steam-lifecycle-adapter.sh stop`

Do not put passwords, Steam Guard codes, tokens or session files in receipts,
Geode, shell history, or logs. Do not adopt or write to the Windows NTFS
library. Installation of a game or Proton runtime is a separate explicit action;
this runbook does not purchase or download games.
