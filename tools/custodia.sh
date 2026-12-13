#!/usr/bin/env bash
set -euo pipefail
umask 077
export GIT_NO_REPLACE_OBJECTS=1 GIT_TERMINAL_PROMPT=0
cd -- "$(dirname -- "$0")/.."
raiz=$HOME/.local/share/baku-resguardo
export PATH="$raiz/bin:$HOME/.local/bin:$PATH"
mkdir -p "$raiz"

frenar() {
  printf 'Sin actualización: %s\n' "$*" >&2
  exit 1
}

congelar() {
  mkdir -p "$raiz/CONGELADO"
  printf 'CONGELADO: %s. Se mantienen el fork y la instalación actual.\n' "$*"
}

permitir_cambios() {
  [[ ! -e $raiz/CONGELADO && ! -L $raiz/CONGELADO ]] || frenar 'CONGELADO. Requiere decisión de la persona.'
}

case ${1:-} in
  congelar) congelar 'corte solicitado'; exit 0 ;;
  revisar|aprobar) ;;
  *) frenar 'Usá revisar, aprobar HUELLA o congelar.' ;;
esac
exec 9>"$raiz/custodia.lock"
flock -n 9 || { echo 'Ya hay una revisión en curso.' >&2; exit 1; }
permitir_cambios
[[ $(git branch --show-current) == chore/resguardo-gratuito ]] || frenar 'No es la rama de mantenimiento.'
[[ $(git remote get-url --all upstream) == https://github.com/anomalyco/baku.git ]] || frenar 'Cambió el origen.'
[[ $(git remote get-url --all --push origin) == git@github-zycness:zycness/baku.git ]] || frenar 'Cambió el destino de publicación.'
[[ $(git remote get-url --all origin) == git@github-zycness:zycness/baku.git ]] || frenar 'Cambió el fork.'
[[ $(gh api user --jq .login) == zycness ]] || frenar 'La cuenta activa no es zycness.'
gh api repos/zycness/baku | jq -e '.id == 1494467795 and .owner.login == "zycness" and .parent.id == 1488610675 and .permissions.push' >/dev/null || frenar 'No se pudo confirmar la identidad del fork.'
gh api repos/zycness/baku/actions/permissions | jq -e '.enabled == false' >/dev/null || frenar 'No se confirmó que Actions esté desactivado en el fork.'
gh api repos/anomalyco/baku | jq -e '.id == 1488610675 and .full_name == "anomalyco/baku" and .private == false and .default_branch == "dev" and .archived == false' >/dev/null || frenar 'Revisá la visibilidad, el dueño y la rama del original.'

release=$(gh api repos/anomalyco/baku/releases/latest)
tag=$(jq -er 'select(.draft == false and .prerelease == false) | .tag_name' <<< "$release")
[[ $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || frenar 'Formato de versión estable desconocido.'
git -c fetch.pruneTags=false -c remote.upstream.pruneTags=false fetch -q --no-tags --prune --atomic --no-write-fetch-head upstream \
  '+refs/heads/*:refs/baku-candidato/heads/*' '+refs/tags/*:refs/baku-candidato/tags/*'
manifiesto=$(git for-each-ref --format='%(objectname) %(refname)' refs/baku-candidato/heads/ refs/baku-candidato/tags/ | LC_ALL=C sort)
dev=$(git rev-parse --verify 'refs/baku-candidato/heads/dev^{commit}')
estable=$(git rev-parse --verify "refs/baku-candidato/tags/$tag^{commit}")
for revision in "$dev" "$estable"; do
  licencia=$(git rev-parse --verify "$revision:LICENSE" 2>/dev/null || true)
  if [[ $licencia != f6a563821d8d5ded1c2601db6d2e0f8802f7275c ]] || ! git show "$revision:Cargo.toml" | grep -Fx 'license = "GPL-3.0-or-later"' >/dev/null; then
    congelar "cambio o falta de licencia en $revision"
    exit 1
  fi
  [[ $(git rev-parse --verify "$revision:.github/release/signing.pub") == 6098eb7fb957036743414cd4e7b843eab6e4e5cf ]] || frenar 'Cambió la clave de publicación.'
done
huella=$({
  printf '%s\n' "$manifiesto"
  jq -cS '{id,tag_name,body,assets:[.assets[]|{name,digest,id}]}' <<< "$release"
} | sha256sum | cut -d' ' -f1)
printf 'dev=%s estable=%s commit=%s licencia=GPL-3.0-or-later\nhuella=%s\n' "$dev" "$tag" "$estable" "$huella"
if [[ $1 == revisar ]]; then
  git log -12 --format='%h %s' "refs/remotes/origin/dev..$dev"
  exit 0
fi
[[ ${2:-} == "$huella" ]] || frenar 'La revisión no coincide con el candidato. Revisalo de nuevo.'
source tools/resguardar-git.sh
source tools/resguardar-version.sh
guardar_version "$tag" "$release"
archivo="$raiz/$huella.bundle"
temporal=$(mktemp -d "$raiz/.git.XXXXXXXX")
trap 'rm -rf -- "$temporal"' EXIT
if [[ ! -f $archivo ]]; then
  origen="$temporal/copia.bundle"
  git bundle create "$temporal/copia.bundle" --glob='refs/baku-candidato/*'
else
  origen=$archivo
fi
git init -q --bare "$temporal/restaurado"
git -C "$temporal/restaurado" bundle verify "$origen" >/dev/null
recuperado=$(git -C "$temporal/restaurado" bundle unbundle "$origen" | LC_ALL=C sort)
[[ $recuperado == "$manifiesto" ]] || frenar 'La copia no contiene exactamente las referencias aprobadas.'
if [[ $origen != "$archivo" ]]; then
  mv -nT -- "$origen" "$archivo"
  [[ ! -e $origen ]] || frenar 'Cambió el archivo de destino del resguardo.'
fi
resguardar_git "$dev" "$tag" "$estable" "$manifiesto"
git fetch -q --atomic --no-tags origin 'refs/heads/*:refs/remotes/origin/*' 'refs/tags/*:refs/tags/*'
printf 'Resguardo local: %s\n' "$archivo"
permitir_cambios
actualizar_version "$tag" "$release"
