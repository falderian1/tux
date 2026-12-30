# Maintainer: local build
pkgname=tux-local
pkgver=0.1.0
pkgrel=3
pkgdesc="local development service manager TUI"
arch=('x86_64')
depends=('gcc-libs')
checkdepends=('tmux' 'python')
makedepends=('cargo')
provides=('tux')
conflicts=('tux')
license=('custom')
options=('!debug')

_srcdir="$startdir"

build() {
  cd "$_srcdir"
  cargo build --release --locked
}

package() {
  install -Dm755 "$_srcdir/target/release/tux" "$pkgdir/usr/bin/tux"
}
