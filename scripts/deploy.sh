#!/bin/sh
# 在部署主機上執行：下載 GitHub Release 的預編譯檔，打包成映像並重啟。
# 用法：在含 .env 的部署目錄執行 sh <路徑>/deploy.sh v0.1.1（或設定 APP_DIR）
set -eu

tag=${1:?用法：deploy.sh <版本標籤，例如 v0.1.1>}
case $tag in
  v*[!A-Za-z0-9._-]*) echo "版本標籤格式不正確：$tag" >&2; exit 1 ;;
  v?*) ;;
  *) echo "版本標籤須以 v 開頭：$tag" >&2; exit 1 ;;
esac
cd "${APP_DIR:-$PWD}"
# 支援兩種目錄結構：README 的 app/docker（專案名 cracamole），以及原始碼直接放在根目錄的 docker。
if [ -f app/docker/compose.yml ]; then
  dir=app/docker project=cracamole
else
  dir=docker project=docker
fi
[ -f .env ] && [ -f "$dir/compose.yml" ] || { echo "$(pwd) 缺少 .env 或 compose.yml" >&2; exit 1; }

compose() {
  if [ -f "$dir/compose.lan.yml" ]; then
    docker compose -p "$project" --env-file .env -f "$dir/compose.yml" -f "$dir/compose.lan.yml" "$@"
  else
    docker compose -p "$project" --env-file .env -f "$dir/compose.yml" "$@"
  fi
}

# 等容器回報健康；逾時或容器消失視為失敗。
healthy() {
  i=0
  while [ "$i" -lt 60 ]; do
    id=$(compose ps -q cracamole)
    [ -n "$id" ] && [ "$(docker inspect -f '{{.State.Health.Status}}' "$id")" = healthy ] && return 0
    i=$((i + 1))
    sleep 2
  done
  return 1
}

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
name=cracamole-web-x86_64-linux.tar.gz
base=https://github.com/${REPO:-meteorssky/cracamole}/releases/download/$tag
curl -fsSL --retry 3 -o "$work/$name" "$base/$name"
curl -fsSL --retry 3 -o "$work/$name.sha256" "$base/$name.sha256"
(cd "$work" && sha256sum -c "$name.sha256")
mkdir "$work/context"
tar -xzf "$work/$name" -C "$work/context"

# 只保留目前版本與前一版，避免小磁碟被舊映像塞滿。
current=$(docker image inspect -f '{{.Id}}' cracamole-web:local 2>/dev/null || true)
older=$(docker image inspect -f '{{.Id}}' cracamole-web:previous 2>/dev/null || true)
docker build -t cracamole-web:local "$work/context"
new=$(docker image inspect -f '{{.Id}}' cracamole-web:local)
if [ -n "$current" ] && [ "$current" != "$new" ]; then
  docker tag "$current" cracamole-web:previous
  if [ -n "$older" ] && [ "$older" != "$current" ] && [ "$older" != "$new" ]; then
    docker rmi "$older" >/dev/null 2>&1 || true
  fi
fi

if compose up -d --no-build && healthy; then
  echo "已部署 $tag"
  exit 0
fi

echo "部署 $tag 失敗，容器日誌：" >&2
compose logs --tail 30 cracamole >&2 || true
if [ -n "$current" ] && [ "$current" != "$new" ]; then
  docker tag "$current" cracamole-web:local
  if compose up -d --no-build && healthy; then
    echo "已回退到部署前的版本" >&2
  else
    echo "回退後仍不健康，請手動檢查" >&2
  fi
fi
exit 1
