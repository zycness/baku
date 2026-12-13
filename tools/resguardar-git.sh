#!/usr/bin/env bash

resguardar_git() (
  set -euo pipefail
  export GIT_NO_REPLACE_OBJECTS=1
  local sha_dev=${1:?Falta el SHA de dev} tag_estable=${2:?Falta la etiqueta estable} sha_estable=${3:?Falta el SHA estable}
  local candidatas=${4:?Falta el manifiesto aprobado} sha candidata ref anterior objeto_estable commit_estable existente
  local -A publicadas=() esperadas=()
  local -a cambios=()

  leer_origin() {
    local listado oid nombre
    listado=$(git ls-remote --refs --heads --tags origin) || return 1
    publicadas=()
    while IFS=$'\t' read -r oid nombre; do
      [[ -n $nombre ]] && publicadas["$nombre"]=$oid
    done <<< "$listado"
    return 0
  }

  leer_origin || return 1
  while read -r sha candidata; do
    [[ $sha =~ ^[0-9a-f]{40}$ && $candidata =~ ^refs/baku-candidato/(heads|tags)/[a-zA-Z0-9._/+@-]+$ ]] || {
      printf 'Revisá la referencia candidata: %s\n' "$candidata" >&2
      return 1
    }
    ref=refs/${candidata#refs/baku-candidato/}
    case $ref in
      refs/heads/zycness|refs/heads/zycness/*|refs/tags/zycness|refs/tags/zycness/*|\
      refs/heads/chore|refs/heads/chore/resguardo-gratuito|refs/heads/chore/resguardo-gratuito/*)
        printf 'Upstream usa una referencia reservada: %s\n' "$ref" >&2
        return 1 ;;
    esac
    anterior=${publicadas[$ref]-}
    if [[ $ref == refs/heads/* && $ref != refs/heads/dev && -z $anterior ]]; then
      for existente in "${!publicadas[@]}"; do
        if [[ $ref == "$existente/"* || $existente == "$ref/"* ]]; then
          ref=refs/tags/zycness/upstream/$sha/${ref#refs/heads/}
          break
        fi
      done
    fi
    if [[ $ref == refs/heads/* && -n $anterior && $anterior != "$sha" ]]; then
      if ! git cat-file -e "$anterior" || ! git merge-base --is-ancestor "$anterior" "$sha"; then
        if [[ $ref == refs/heads/dev ]]; then
          printf 'No se puede avanzar dev sin sobrescribir la historia de origin.\n' >&2
          return 1
        fi
        ref=refs/tags/zycness/upstream/$sha/${ref#refs/heads/}
        printf 'Se conserva la rama de origin. Copia de upstream: %s\n' "$ref"
      fi
    fi
    esperadas["$ref"]=$sha
  done <<< "$candidatas"

  objeto_estable=${esperadas[refs/tags/$tag_estable]-}
  if [[ ${esperadas[refs/heads/dev]-} != "$sha_dev" || -z $objeto_estable ]]; then
    printf 'Las referencias candidatas no corresponden a la revisión aprobada.\n' >&2
    return 1
  fi
  commit_estable=$(git rev-parse --verify "$objeto_estable^{commit}") || return 1
  if [[ $commit_estable != "$sha_estable" ]]; then
    printf 'La etiqueta %s no apunta al commit aprobado.\n' "$tag_estable" >&2
    return 1
  fi
  esperadas["refs/tags/zycness/gratis-$sha_dev"]=$sha_dev
  esperadas["refs/tags/zycness/estable-$tag_estable"]=$sha_estable

  for ref in "${!esperadas[@]}"; do
    anterior=${publicadas[$ref]-}
    [[ $anterior != "${esperadas[$ref]}" ]] || continue
    if [[ -n $anterior && $ref == refs/tags/* ]]; then
      printf 'La referencia inmutable %s ya existe con otro objeto.\n' "$ref" >&2
      return 1
    fi
    cambios+=("$ref ${anterior:-0000000000000000000000000000000000000000} ${esperadas[$ref]}")
  done
  if (( ${#cambios[@]} )); then
    local peticion
    peticion=$(printf '%s\n' "${cambios[@]}" | jq -Rn '{
      query: "mutation($input:UpdateRefsInput!){updateRefs(input:$input){clientMutationId}}",
      variables: {input: {
        repositoryId: "R_kgDOWRPE0w",
        refUpdates: [inputs | split(" ") | {name: .[0], beforeOid: .[1], afterOid: .[2], force: false}]
      }}
    }') || return 1
    permitir_cambios
    gh api graphql --input - <<< "$peticion" | jq -e '.data.updateRefs != null and (.errors | not)' >/dev/null || return 1
    leer_origin || return 1
  fi
  for ref in "${!esperadas[@]}"; do
    if [[ ${publicadas[$ref]-} != "${esperadas[$ref]}" ]]; then
      printf 'No se pudo verificar %s en origin.\n' "$ref" >&2
      return 1
    fi
  done
  printf 'Origin: %d referencias verificadas, %d cambios.\n' "${#esperadas[@]}" "${#cambios[@]}"
)
