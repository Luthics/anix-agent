# Anix Official Plugins

The standalone official plugins (`desktop-view`, `tech-tree`, and future plugins) have been extracted into their own repository: **`anix-plugins`** (locally at `../anix-plugins`).

Keeping plugins in a dedicated repository ensures `anix-agent` core stays strictly orthogonal and zero-bloat while plugins version, build, and release independently via standard POSIX plugin contracts (`anix-agent plugin install <dir>`).
