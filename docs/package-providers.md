# Package providers

`loam package` is the platform resolver for optional desktop apps carried by a
Spore Store recipe. It is not a second store, registry, or installer: the
catalog owner supplies the recipe (`provider`, `id`, `kind`), and this command
returns a typed plan.

```sh
loam package detect --json
loam package plan --provider apt --id blender --json
loam package plan --provider brew --id blender --kind cask --json
loam package plan --provider flatpak --id org.blender.Blender --json
loam package install --provider flatpak --id org.blender.Blender --yes
```

## Supported first slices

| Provider | Detection | Read-only plan | Explicit user install |
|---|---|---|---|
| Homebrew formula/cask | `brew --version` | `brew list --versions`, `brew info --json=v2` | `brew install [--cask] ID` |
| Ubuntu/Debian APT | `apt-get --version` | `apt-cache policy`, `apt-get --simulate install` | never from this adapter; system elevation is handed to the approved host installer |
| Arch/Omarchy pacman | `pacman --version` + `/etc/os-release` | `pacman -Q`, `pacman -Si`; Omarchy is detected and its managed command preferred | never from this adapter; system elevation is handed to the approved host installer |
| Flatpak | `flatpak --version` | `flatpak list --app`, `flatpak remote-info --user` | `flatpak install --user --noninteractive` |

AUR is refused unless the recipe explicitly marks it reviewed and passes
`--aur-reviewed`; official repositories are the default. DNF, Nix and OCI are
future adapters and are not claimed.

## Truthful ownership

- Homebrew and Flatpak installs are adapter-owned and keep one previous
  generation where the provider permits it.
- APT and pacman adoption reports `ownership=external`,
  `rollback=manager-managed`; arbitrary rollback is not promised.
- Already-installed packages are adopted (`action=adopt`), not reinstalled or
  claimed for uninstall by the adapter.
- The plan records provider, id, kind, installed/candidate versions, privilege,
  ownership and rollback capability. Plugin/MCP grants are separate and are
  not decided here.

## Catalog integration

The catalog recipe worker and canonical owner map `SolidCraft`/`Blender` to one
or more provider queries. Examples (only if the recipe names that provider):

```text
Blender     brew cask blender | apt package blender | pacman package blender | flatpak org.blender.Blender
SolidCraft  brew cask <catalog-supplied-id> | flatpak <catalog-supplied-id>
```

The adapter never invents a tap, AUR source, remote, manager, or install command.
