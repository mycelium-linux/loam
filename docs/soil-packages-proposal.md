# `soil:packages` WIT proposal

There is no `soil:packages` WIT contract in the current tree. `soil:spore`
covers Spore package install/rollback, but not host package managers or
desktop-app recipes. This is a proposal only; no WIT package or architecture
allowlist entry is added until the catalog owner accepts the shape.

```wit
package soil:packages@0.1.0;

interface provider {
  enum manager { homebrew, apt, pacman, flatpak }

  enum kind { formula, cask, package, aur, flatpak }

  record query {
    manager: manager,
    id: string,
    kind: kind,
    aur-reviewed: bool,
  }

  enum action { adopt, install, update, unavailable }

  enum privilege { user, system-elevation }

  enum rollback { previous-generation, manager-managed, none }

  record plan {
    manager: manager,
    id: string,
    installed-version: option<string>,
    candidate-version: option<string>,
    action: action,
    privilege: privilege,
    rollback: rollback,
    command: list<string>,
  }

  detect: func() -> list<manager>;
  plan: func(query: query) -> result<plan, string>;
  install: func(query: query, yes: bool) -> result<plan, string>;
}

world packages {
  import provider;
}
```

Rules the host keeps even if the WIT is accepted:

- catalog recipes, signatures, review and store UI are not in this contract;
- install consent and plugin/MCP grants are separate;
- system package managers report manager-owned rollback, not arbitrary rollback;
- privileged installs are handed to the approved host installer, never `sudo`
  inside this adapter.
