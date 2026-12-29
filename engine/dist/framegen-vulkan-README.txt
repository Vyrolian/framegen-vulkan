framegen-vulkan standalone archive
================================

framegen-vulkan provides Frame Generation for Vulkan games on SteamOS and Linux. The archive includes matching 64-bit and 32-bit Vulkan layers, the command-line tools, and the managed installer.

Frame Generation works out of the box with the built-in optical flow. Lossless Scaling is optional: to use it, install it from Steam, select its lsfg-vk branch under Properties > Betas and turn on Use Lossless Scaling in the settings window.

Install or update
-----------------

1. Close every game currently using framegen-vulkan.
2. Extract the entire archive into a new folder. Do not run the installer from an archive preview.
3. Run ./install from the extracted folder.
4. Confirm the installation location. The installer verifies every managed payload file, safely updates an existing installation, and preserves your profiles.
5. When installation finishes, the installer shows the Steam launch option. Profiles live in ~/.config/framegen-vulkan/conf.toml; check them with ~/.local/bin/fgvk cli validate.

Prepare and launch a game
-------------------------

Installing framegen-vulkan does not activate it for every game. A standalone native or Proton game needs both a matching profile and the launch command.

1. Add a profile to ~/.config/framegen-vulkan/conf.toml. Set active_in to the game's executable, for example Game.exe. Use the game's process, not its launcher or Steam display title. A minimal example:

    version = 2

    [[profile]]
    name = "My game"
    active_in = ["Game.exe"]
    frame_generation_provisioned = true
    frame_generation_enabled = true
    multiplier = 2
    allow_fp16 = false

2. Enable Frame Generation in the profile. If you use Lossless Scaling, set dll to your Lossless.dll path. Settings that need a restart take effect the next time the game starts.
3. Check the file with ~/.local/bin/fgvk cli validate.

Run ~/.local/bin/fgvk with no arguments to open the settings window. It edits the same conf.toml file.

For a native Steam or Proton game, add this under Steam Properties > General > Launch Options:

    ~/.local/bin/fgvk %command%

Keep %command% exactly as written. Set this once per game, then use Steam's Play button normally. If you selected a custom installation prefix, use the fgvk path shown by the installer's completion message instead.

For a direct desktop command, replace %command% with the actual game executable and arguments:

    ~/.local/bin/fgvk "/path/to/your-game"

Flatpak games, launchers, and emulators require the matching framegen-vulkan runtime extension and preparation for each application. Installing the extension does not prepare Flatpaks. Run ./install-flatpak from the extracted Flatpak archive to install the extension. Follow the Flatpak setup link below for runtime selection, configuration/DLL access, and sandbox environment, then restart and launch the app normally. The host fgvk command does not replace that preparation.

Update
------

Download and fully extract the newer framegen-vulkan archive, close games using framegen-vulkan, and run ./install from the extracted folder. The installer replaces only the managed payload and preserves your profiles and settings. If you changed one of its files, your version stays beside the new one with .saved-1 or a higher number at the end of its name.

The complete payload is verified and staged before any installed file is replaced. If a later update step fails, the installer restores the previous files and selected Renderer version. Check destination permissions and available disk space before retrying; do not run the user-local installer with sudo. If restoration also fails, the installer reports where it retained recovery backups.

Uninstall
---------

Run:

    ~/.local/bin/fgvk uninstall

The first confirmation removes the managed native Renderer while preserving modified files and your profiles. Shared Flatpak runtime extensions remain installed.

The uninstaller then separately asks whether to remove profiles, settings, and diagnostics from ~/.config/framegen-vulkan. Declining keeps them for a later installation. Accepting permanently removes them. Your own themes and other files in that directory stay.

Documentation and support
-------------------------

In the framegen-vulkan source repository, see:

  README.md                           Installation and launch
  engine/docs/CONFIGURATION.md         Profiles and settings
  engine/docs/FLATPAK-GUIDE.md         Flatpak setup
  engine/docs/TROUBLESHOOTING.md       Troubleshooting
  engine/docs/COLLECT_DIAGNOSTICS.md   Diagnostics
