/* 构建前准备 ffmpeg.exe（仅 Windows）。
 *
 * 导出 MP4 时 Rust 侧会用 `ffmpeg -c copy` 把本地 HLS 无损重封装成标准 MP4；
 * 找不到 ffmpeg 会自动降级为「分片顺序拼接」，所以这里下载失败绝不能让出包失败。
 *
 * 放在 beforeBuildCommand 而不是 CI 脚本里，是为了让 Windows / Linux / Android
 * 各条构建线共用同一处逻辑，也避免改动 .github/workflows 下的文件。
 */
import { existsSync, mkdirSync, statSync } from "node:fs";
import { join } from "node:path";
import { execFileSync } from "node:child_process";

const RES = join("src-tauri", "resources");
const TARGET = join(RES, "ffmpeg.exe");
const URL = "https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip";

if (process.platform !== "win32") {
  console.log("[ffmpeg] 非 Windows 构建，跳过（该平台导出走无损拼接）");
  process.exit(0);
}
if (existsSync(TARGET) && statSync(TARGET).size > 1024 * 1024) {
  console.log("[ffmpeg] 已存在，跳过下载");
  process.exit(0);
}

try {
  mkdirSync(RES, { recursive: true });
  const tmp = process.env.TEMP || process.env.TMP || ".";
  const zip = join(tmp, "hghub-ffmpeg.zip");
  const work = join(tmp, "hghub-ffmpeg-extract");
  const ps = [
    "$ErrorActionPreference = 'Stop'",
    `Invoke-WebRequest -Uri '${URL}' -UseBasicParsing -OutFile '${zip}'`,
    `Expand-Archive -Path '${zip}' -DestinationPath '${work}' -Force`,
    `$exe = Get-ChildItem '${work}' -Recurse -Filter ffmpeg.exe | Select-Object -First 1`,
    "if (-not $exe) { throw 'zip 里没找到 ffmpeg.exe' }",
    `Copy-Item $exe.FullName '${TARGET}' -Force`,
  ].join("; ");
  execFileSync("powershell", ["-NoProfile", "-Command", ps], {
    stdio: "inherit",
    timeout: 5 * 60 * 1000,
  });
  console.log("[ffmpeg] 已准备", (statSync(TARGET).size / 1048576).toFixed(1), "MB");
} catch (e) {
  // 关键：不抛出去，构建照常完成；App 里导出会自动降级为无损拼接
  console.warn("[ffmpeg] 下载/解压失败，本次安装包不含 ffmpeg：", e?.message || e);
}
process.exit(0);
