#!/usr/bin/env bash
# 下载 mitmproxy 官方预编译包，解压为 LogLens 的内置抓包资源。
#
# 用法: bash scripts/prepare-mitmproxy.sh [--force] [--version <v>]
#
#   --force         已有资源也重新下载并覆盖（升级内置版本时用）
#   --version <v>   指定版本，默认 12.3.1
#
# 产物: src-tauri/resources/mitmproxy/
#   VERSION                    记录内置版本，供幂等判断与 Rust 端读取
#   runtime/                   macOS：去掉 .app 后缀的运行时目录
#   <解压后的原始目录/文件>      linux 是 mitmproxy-<v>-linux-*/
#
# macOS 官方包是 mitmproxy.app/，但 .app 后缀会让 macOS 把它当独立应用做
# Gatekeeper 校验（弹「已损坏」）。这里把外壳改名为普通目录 runtime/，
# 并把 Contents/Frameworks/ 改名为 Contents/MacOS/_internal/（PyInstaller
# 在非 bundle 布局下定位 Python 运行时的位置）。
#
# 关键：不能用软链 _internal → ../Frameworks。Tauri 复制 resources 到
# target/debug 与安装包时会把软链丢掉，导致运行时报 "Failed to load Python
# shared library .../_internal/libpython3.15.dylib"。必须是真实目录。
#
# 同理，官方包内部还有 20+ 个交叉软链（Frameworks/* ↔ Resources/*）。
# Frameworks 改名后这些相对软链会断链：tauri-build 收集资源时逐项检查
# path.exists()，断链直接报 `resource path ... doesn't exist`，且即使放行，
# 复制阶段对「指向目录的软链」调用 fs::copy 也会失败。所以改名之前先把
# 包内所有软链实体化（解引用复制），保证产物里零软链。
#
# 设计原则：下载/解压失败就 fail-fast，绝不留下残缺资源目录——
# 一个"看着有、实际跑不起来"的内置资源比明确缺失更难排查。

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DEST="$ROOT/src-tauri/resources/mitmproxy"
VERSION="12.3.1"
BASE="https://downloads.mitmproxy.org"
FORCE=0

# 把 root 下所有符号链接替换为真实文件/目录（解引用复制）。
# 链接目标可能是相对路径，也可能同样指向另一个软链，循环处理到零软链为止。
materialize_symlinks() {
  local root="$1" links_file link target base resolved guard=0
  links_file="$(mktemp "${TMPDIR:-/tmp}/loglens-mitm-links.XXXXXX")"
  while :; do
    find "$root" -type l -print0 > "$links_file"
    [ -s "$links_file" ] || break
    while IFS= read -r -d '' link; do
      [ -L "$link" ] || continue  # 本轮之前的复制可能已经把它实体化
      target="$(readlink "$link")"
      case "$target" in
        /*) resolved="$target" ;;
        *)
          base="$(cd "$(dirname "$link")" && pwd -P)/$(dirname "$target")"
          resolved="$(cd "$base" 2>/dev/null && pwd -P)/$(basename "$target")"
          ;;
      esac
      if [ ! -e "$resolved" ]; then
        echo "软链目标不存在: $link -> $target" >&2
        rm -f "$links_file"
        return 1
      fi
      rm "$link"
      cp -RLp "$resolved" "$link"
    done < "$links_file"
    guard=$((guard + 1))
    if [ "$guard" -ge 10 ]; then
      echo "软链实体化超过 10 轮，疑似循环引用: $root" >&2
      rm -f "$links_file"
      return 1
    fi
  done
  rm -f "$links_file"
}

if [ -t 1 ]; then
  GREEN=$'\033[32m'; YELLOW=$'\033[33m'; RED=$'\033[31m'; RESET=$'\033[0m'
else
  GREEN=""; YELLOW=""; RED=""; RESET=""
fi

while [ $# -gt 0 ]; do
  case "$1" in
    --force) FORCE=1 ;;
    --version)
      shift
      if [ $# -eq 0 ]; then echo "缺少 --version 参数"; exit 3; fi
      VERSION="$1"
      ;;
    -h|--help)
      sed -n '2,16p' "${BASH_SOURCE[0]}"
      exit 0
      ;;
    *) echo "未知参数: $1"; exit 3 ;;
  esac
  shift
done

os="$(uname -s)"
arch="$(uname -m)"
case "$os" in
  Darwin)
    case "$arch" in
      arm64|aarch64) pkg="mitmproxy-$VERSION-macos-arm64.tar.gz" ;;
      x86_64)        pkg="mitmproxy-$VERSION-macos-x86_64.tar.gz" ;;
      *) echo "${RED}不支持的 macOS 架构: $arch${RESET}"; exit 2 ;;
    esac
    ;;
  Linux)
    case "$arch" in
      x86_64)        pkg="mitmproxy-$VERSION-linux-x86_64.tar.gz" ;;
      aarch64|arm64) pkg="mitmproxy-$VERSION-linux-aarch64.tar.gz" ;;
      *) echo "${RED}不支持的 Linux 架构: $arch${RESET}"; exit 2 ;;
    esac
    ;;
  *) echo "${RED}此脚本仅支持 macOS / Linux，Windows 请用 prepare-mitmproxy.ps1${RESET}"; exit 2 ;;
esac

url="$BASE/$VERSION/$pkg"
echo "mitmproxy 内置资源准备 · $os $arch · v$VERSION"
echo "  下载: $url"

if [ "$FORCE" -eq 0 ] && [ -f "$DEST/VERSION" ] && [ "$(cat "$DEST/VERSION")" = "$VERSION" ]; then
  echo "${GREEN}已存在 v$VERSION 资源，跳过（--force 可强制重下）${RESET}"
  exit 0
fi

tmp="$(mktemp -d "${TMPDIR:-/tmp}/loglens-mitm-dl.XXXXXX")"
cleanup() { rm -rf "$tmp"; }
trap cleanup EXIT

archive="$tmp/$pkg"
if ! curl -fL --retry 2 --connect-timeout 15 --max-time 600 "$url" -o "$archive"; then
  echo "${RED}下载失败: $url${RESET}" >&2
  exit 1
fi
if [ ! -s "$archive" ]; then
  echo "${RED}下载结果为空: $url${RESET}" >&2
  exit 1
fi

# 先解压到临时目录，验证结构完整后再整体搬到 DEST。
extract="$tmp/extract"
mkdir -p "$extract"
case "$pkg" in
  *.tar.gz) tar xzf "$archive" -C "$extract" ;;
  *.zip)    unzip -q "$archive" -d "$extract" ;;
esac

case "$os" in
  Darwin)
    if [ ! -x "$extract/mitmproxy.app/Contents/MacOS/mitmdump" ]; then
      echo "${RED}解压结果缺少 mitmproxy.app/Contents/MacOS/mitmdump${RESET}" >&2
      exit 1
    fi
    # 去掉 .app 外壳：改名 + 把 Frameworks 落成 Contents/MacOS/_internal 真实目录。
    # Info.plist / _CodeSignature 只服务于 App 外壳，删掉后不再被 LaunchServices
    # 当独立应用校验（也就不会弹「已损坏」），命令行调用不受影响（已实测）。
    # 必须在原布局下先把内部交叉软链全部实体化，再改 Frameworks 的名字；
    # 否则 Frameworks/* → ../Resources/* 与 Resources/* → ../Frameworks/*
    # 会集体断链，tauri-build 收集资源时直接报错。
    materialize_symlinks "$extract/mitmproxy.app/Contents"
    mv "$extract/mitmproxy.app" "$extract/runtime"
    mv "$extract/runtime/Contents/Frameworks" "$extract/runtime/Contents/MacOS/_internal"
    rm -rf "$extract/runtime/Contents/_CodeSignature" "$extract/runtime/Contents/Info.plist"
    ;;
  Linux)
    if ! find "$extract" -maxdepth 3 -type f -name mitmdump -perm -u+x | grep -q .; then
      echo "${RED}解压结果里找不到可执行的 mitmdump${RESET}" >&2
      exit 1
    fi
    ;;
esac

# 整体替换，避免旧版本残留文件混进新版本。
rm -rf "$DEST"
mkdir -p "$(dirname "$DEST")"
mv "$extract" "$DEST"
printf '%s\n' "$VERSION" > "$DEST/VERSION"

echo "${GREEN}完成: $DEST${RESET}"
echo "  内置版本: $VERSION"
echo "  顶层内容: $(ls "$DEST" | tr '\n' ' ')"
