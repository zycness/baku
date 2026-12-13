#!/usr/bin/env bash

guardar_version() (
  set -euo pipefail
  umask 077
  local tag=$1 release=${2:?Falta el manifiesto del lanzamiento} raiz="$HOME/.local/share/baku-resguardo"
  local clave="$raiz/clave-publicacion.pem" destino="$raiz/$tag" carpeta temporal=''
  local huella=6cc14291c10faf5bb84bf7d74cb03d7ee79cf2d90f52b7dd7d039655f6afe48c
  [[ $tag =~ ^v(0|[1-9][0-9]*)(\.(0|[1-9][0-9]*)){2}$ ]] || {
    echo 'Se necesita una versión estable con formato vX.Y.Z.' >&2
    exit 1
  }
  [[ -f $clave && ! -L $clave ]] && printf '%s  %s\n' "$huella" "$clave" | sha256sum --check --status || {
    echo "Falta la clave original o cambió su huella. Revisá $clave antes de continuar." >&2
    exit 1
  }

  carpeta=$destino
  if [[ ! -e $destino && ! -L $destino ]]; then
    temporal=$(mktemp -d "$raiz/.$tag.XXXXXX") || exit 1
    trap 'rm -rf -- "$temporal"' EXIT
    carpeta=$temporal
    gh release download "$tag" --repo anomalyco/baku --dir "$carpeta" || exit 1
  fi
  [[ -d $carpeta && ! -L $carpeta ]] && cd -- "$carpeta" || {
    echo "Revisá el directorio de resguardo de $tag. No se reemplazó." >&2
    exit 1
  }
  local archivo paquetes=("baku-${tag#v}-darwin-arm64.tar.xz" "baku-${tag#v}-linux-x64.tar.zst" install.sh)
  shopt -s dotglob nullglob
  local archivos=(*)
  for archivo in SHA256SUMS SHA256SUMS.sig SHA256SUMS.sshsig "${paquetes[@]}"; do
    [[ ${#archivos[@]} == 6 && -f $archivo && ! -L $archivo && -s $archivo ]] || {
      echo "Resguardo incompleto o formato inesperado. Revisá los seis archivos de $tag." >&2
      exit 1
    }
  done
  local esperadas obtenidas
  esperadas=$(jq -er --arg tag "$tag" '
    select(.tag_name == $tag and (.assets | length) == 6)
    | .assets[] | select(.digest | test("^sha256:[0-9a-f]{64}$"))
    | (.digest[7:] + "  " + .name)' <<< "$release" | LC_ALL=C sort) || exit 1
  obtenidas=$(sha256sum -- "${archivos[@]}" | LC_ALL=C sort) || exit 1
  [[ $obtenidas == "$esperadas" ]] || {
    echo "Los archivos de $tag no son los del lanzamiento aprobado." >&2
    exit 1
  }
  openssl pkeyutl -verify -pubin -inkey "$clave" -rawin -in SHA256SUMS -sigfile SHA256SUMS.sig >/dev/null || {
    echo "No se pudo verificar la firma de $tag. Revisá OpenSSL 3 y la publicación original." >&2
    exit 1
  }
  sha256sum "${paquetes[@]}" | cmp -s - SHA256SUMS || {
    echo "Los nombres, el orden o las sumas de $tag no coinciden con el manifiesto firmado. Revisá la publicación." >&2
    exit 1
  }
  if [[ -n $temporal ]]; then
    mv -nT -- "$temporal" "$destino" && [[ ! -e $temporal ]] || exit 1
    trap - EXIT
  fi
  echo "Resguardo verificado: $destino"
)

actualizar_version() (
  set -euo pipefail
  local tag=$1 nueva=${1#v} prefijo="$HOME/.local/share/baku" ba="$HOME/.local/bin/ba"
  local formato='^(0|[1-9][0-9]*)(\.(0|[1-9][0-9]*)){2}$' salida actual mayor
  salida=$("$ba" --version) || exit 1
  actual=${salida#ba }
  actual=${actual%% *}
  [[ $tag == v"$nueva" && $nueva =~ $formato && $salida == 'ba '* && $actual =~ $formato ]] || {
    echo 'Revisá la etiqueta y la salida de ba --version. Se requieren versiones estables X.Y.Z.' >&2
    exit 1
  }
  mayor=$(printf '%s\n' "$actual" "$nueva" | sort -V | tail -n 1) || exit 1
  if [[ $mayor == "$actual" ]]; then
    echo "Se conserva ba $actual. $tag no es más nueva."
    exit 0
  fi

  local destino="$prefijo/versions/$nueva" temporal candidato
  local libre='(.sessions | type == "array") and .count == (.sessions | length) and all(.sessions[]; .running == false and .stale == true)'
  [[ $(readlink "$ba") == "$prefijo/current/bin/ba" && $(readlink "$prefijo/current") == "versions/$actual" &&
     ! -L $destino ]] &&
    jq -e --arg raiz "$prefijo" '.app == "baku" and .root == $raiz and .channel == "stable" and .method == "direct"' "$prefijo/install.json" >/dev/null || {
    echo "Revisá los enlaces, el recibo estable y el destino $destino. No se reemplazó nada." >&2
    exit 1
  }
  "$ba" daemon list | jq -e "$libre" >/dev/null || {
    echo 'Revisá ba daemon list y reintentá cuando no queden sesiones vivas.' >&2
    exit 1
  }
  guardar_version "$tag" "$2" || exit 1
  permitir_cambios
  temporal=$(mktemp -d "$prefijo/.ba.XXXXXX") || exit 1
  trap 'rm -rf -- "$temporal"' EXIT
  local copia="$HOME/.local/share/baku-resguardo/$tag"
  BAKU_PREFIX="$temporal/baku" BAKU_INSTALL="$temporal/bin" BAKU_CHANNEL=stable BAKU_RELEASE_URL="file://$copia" \
    sh "$copia/install.sh" install --version "$nueva" || exit 1
  candidato="$temporal/baku/versions/$nueva"
  salida=$("$candidato/bin/ba" --version) || exit 1
  [[ $salida == "ba $nueva "* && $(readlink "$temporal/baku/current") == "versions/$nueva" ]] || {
    echo "El instalador no preparó ba $nueva con el formato esperado. Revisá la publicación." >&2
    exit 1
  }

  unset BAKU_SOCKET BAKU_TOKEN BA_DAEMON_BIN
  export BAKU_DAEMON_BIN="$candidato/bin/ba-daemon"
  local runtime
  runtime=$(mktemp -d /tmp/ba-vigia.XXXXXXXX) || exit 1
  local sesion=("$candidato/bin/ba" --runtime-dir "$runtime" --session resguardo)
  trap '
    if ! "${sesion[@]}" daemon stop | jq -e ".stopped == true" >/dev/null; then
      echo "Revisá la sesión resguardo en $runtime. Se conservó la instalación anterior." >&2
      exit 1
    fi
    rm -rf -- "$temporal" "$runtime"
  ' EXIT
  "${sesion[@]}" session.ping --json '{"init_gpu":true}' | jq -e '.pong and (.daemon_stale | not) and .gpu.enabled == true and .gpu.cycles_device == "CUDA"' >/dev/null || {
    echo "No se confirmó CUDA en $tag. Revisá la GPU y la configuración de Cycles." >&2
    exit 1
  }
  "${sesion[@]}" daemon stop | jq -e '.stopped == true' >/dev/null || exit 1
  trap 'rm -rf -- "$temporal" "$runtime"' EXIT
  unset BAKU_DAEMON_BIN

  [[ $(readlink "$prefijo/current") == "versions/$actual" ]] && "$ba" daemon list | jq -e "$libre" >/dev/null || {
    echo 'Cambió la instalación o hay sesiones vivas. Revisá ba --version y ba daemon list.' >&2
    exit 1
  }
  permitir_cambios
  if [[ -d $destino ]]; then
    [[ ! -L $destino ]] && diff -qr --no-dereference -x __pycache__ -- "$candidato" "$destino" || exit 1
    local reserva
    reserva=$(mktemp -d "$prefijo/.recuperada.XXXXXXXX") || exit 1
    /usr/bin/mv -T -- "$destino" "$reserva/$nueva" || exit 1
    printf 'Se conservó la instalación incompleta en %s/%s\n' "$reserva" "$nueva"
  fi
  /usr/bin/mv -nT -- "$candidato" "$destino" && [[ ! -e $candidato ]] || exit 1
  permitir_cambios
  /usr/bin/mv -Tf -- "$temporal/baku/current" "$prefijo/current" || exit 1
  echo "Se activó ba $nueva con CUDA. Se conservó ba $actual."
)
