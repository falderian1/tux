# Maintainer: local build
# Prebuilt package: installs the GitHub release archive built by GitHub Actions.
# Source build recipe lives in PKGBUILD.source:
#
#   makepkg -si -p PKGBUILD.source

pkgname=tux-local
pkgver=0.1.0
pkgrel=4
pkgdesc='local development service manager TUI (prebuilt)'
arch=('x86_64')
url='https://github.com/falderian1/tux'
depends=('gcc-libs')
provides=('tux')
conflicts=('tux')
license=('custom')
options=('!strip' '!debug')

_asset="tux-$pkgver-x86_64.tar.gz"
_url="https://github.com/falderian1/tux/releases/download/v$pkgver"
source=("$_url/$_asset" "$_url/$_asset.sha256")
sha256sums=('SKIP' 'SKIP')

prepare() {
  cd "$srcdir"
  sha256sum -c "$_asset.sha256"
}

package() {
  cp -a "$srcdir/${_asset%.tar.gz}/." "$pkgdir/"
}
