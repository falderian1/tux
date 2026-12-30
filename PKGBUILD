# Maintainer: local build
pkgname=tux-local
pkgver=0.1.0
pkgrel=4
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

if [[ -z ${BUILDDIR:-} || $BUILDDIR == "$startdir" ]]; then
  BUILDDIR="$startdir/target/makepkg"
fi

build() {
  cd "$startdir"
  export CARGO_TARGET_DIR="$startdir/target"
  cargo build --release --locked --bin tux
  test -x "$startdir/target/release/tux"
}

package() {
  install -Dm755 "$startdir/target/release/tux" "$pkgdir/usr/bin/tux"
}
