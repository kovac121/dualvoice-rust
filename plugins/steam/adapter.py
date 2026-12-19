"""Steam L2 plugin adapter: offline context probing, Big Picture, screenshot, and graceful close."""
from __future__ import annotations

import os
import re
import time
from pathlib import Path, PureWindowsPath

from rapidfuzz.fuzz import ratio

from core.app_names import name_key
from core.context import ContextSnapshot, WindowInfo
from core.pinyin_lite import lazy_pinyin
from core.plugins.contracts import ActionResult, ProbeResult
from core.steam_local import parse_appinfo_localized, parse_non_steam_shortcuts
from core.windows import current_process_elevated, normalize_key

_NON_GAME_EXES = frozenset({
    "explorer.exe",
    "steam.exe",
    "steamwebhelper.exe",
    "python.exe",
    "pythonw.exe",
    "taskmgr.exe",
    "searchhost.exe",
    "shellexperiencehost.exe",
})
_HAS_CJK = re.compile(r"[\u4e00-\u9fff]")


def _read_steam_registry() -> dict:
    if os.name != "nt":
        return {}
    import winreg

    info: dict = {}
    try:
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, r"Software\Valve\Steam") as key:
            for name in ("SteamPath", "SteamExe", "RunningAppID", "BigPictureInForeground"):
                try:
                    info[name] = winreg.QueryValueEx(key, name)[0]
                except FileNotFoundError:
                    continue
    except OSError:
        return {}
    return info


def _scan_steam_games(steam_root: Path) -> dict[int, tuple[str, Path]]:
    """Read-only local parse of libraryfolders.vdf and appmanifest_*.acf."""
    if str(steam_root).startswith(("\\\\", "//")):
        return {}
    libraries = {steam_root}
    vdf = steam_root / "steamapps" / "libraryfolders.vdf"
    if vdf.is_file():
        try:
            text = vdf.read_text(encoding="utf-8", errors="ignore")
            for raw_path in re.findall(r'"path"\s*"([^"]+)"', text):
                cleaned = raw_path.replace("\\\\", "\\")
                if not cleaned.startswith(("\\\\", "//")):
                    libraries.add(Path(cleaned))
        except OSError:
            pass
    games: dict[int, tuple[str, Path]] = {}
    for lib in libraries:
        steamapps = lib / "steamapps"
        if not steamapps.is_dir():
            continue
        for manifest in steamapps.glob("appmanifest_*.acf"):
            try:
                fields = dict(
                    re.findall(
                        r'"([^"\n]+)"\s*"([^"\n]*)"',
                        manifest.read_text(encoding="utf-8", errors="ignore"),
                    )
                )
                appid = int(fields["appid"])
                name = fields["name"].strip()
                installdir = fields.get("installdir", "").strip()
                if name:
                    game_path = steamapps / "common" / installdir if installdir else steamapps
                    games[appid] = (name, game_path)
            except (OSError, ValueError, KeyError):
                continue
    return games


def _path_under(child: str, parent: Path | str) -> bool:
    if not child or not parent:
        return False
    try:
        c = PureWindowsPath(child)
        p = PureWindowsPath(str(parent))
        return c.drive.casefold() == p.drive.casefold() and (
            tuple(part.casefold() for part in c.parts[: len(p.parts)])
            == tuple(part.casefold() for part in p.parts)
        )
    except Exception:
        return False


def _display_name(primary: str, aliases: tuple[str, ...]) -> str:
    cjk_short = [a for a in aliases if _HAS_CJK.search(a) and "（" not in a and "(" not in a]
    if cjk_short:
        return cjk_short[0]
    cjk_any = [a for a in aliases if _HAS_CJK.search(a)]
    return cjk_any[0] if cjk_any else primary


def _matches_game_query(query: str, candidates: list[str]) -> bool:
    q = name_key(query)
    if not q:
        return False
    q_cjk = bool(_HAS_CJK.search(q))
    q_py = "".join(lazy_pinyin(q)).casefold() if q_cjk else ""
    for cand in candidates:
        c = name_key(cand)
        if not c:
            continue
        if q == c or (len(q) >= 2 and (q in c or c in q)):
            return True
        if ratio(q, c) >= 65:
            return True
        if q_cjk and len(q) >= 2 and _HAS_CJK.search(c):
            c_py = "".join(lazy_pinyin(c)).casefold()
            if ratio(q_py, c_py) >= 80:
                return True
    return False


class Adapter:
    def __init__(
        self,
        config: dict,
        *,
        registry_reader=None,
        library_reader=None,
        elevation_reader=None,
    ):
        self.config = dict(config or {})
        self._read_registry = registry_reader or _read_steam_registry
        self._scan_games = library_reader or _scan_steam_games
        self._is_elevated = elevation_reader or current_process_elevated
        self._cache_at = 0.0
        self._games_cache: dict[int, tuple[str, Path]] = {}
        self._aliases_cache: dict[int, tuple[str, ...]] = {}
        self._shortcuts_cache: list[dict] = []

    def _steam_exe(self, reg: dict) -> Path | None:
        raw_exe = reg.get("SteamExe")
        if isinstance(raw_exe, str) and raw_exe and not raw_exe.startswith(("\\\\", "//")):
            candidate = Path(raw_exe)
            if candidate.suffix.casefold() == ".exe" and candidate.is_file():
                return candidate
        raw_path = reg.get("SteamPath")
        if isinstance(raw_path, str) and raw_path and not raw_path.startswith(("\\\\", "//")):
            candidate = Path(raw_path) / "steam.exe"
            if candidate.is_file():
                return candidate
        return None

    def _refresh_cache(self, reg: dict):
        now = time.monotonic()
        if self._cache_at and now - self._cache_at < 30.0:
            return
        raw_path = reg.get("SteamPath")
        if not isinstance(raw_path, str) or not raw_path:
            return
        root = Path(raw_path)
        self._games_cache = self._scan_games(root)
        self._aliases_cache = parse_appinfo_localized(
            root / "appcache" / "appinfo.vdf", set(self._games_cache)
        )
        self._shortcuts_cache = parse_non_steam_shortcuts(root)
        self._cache_at = now

    def _games(self, reg: dict) -> dict[int, tuple[str, Path]]:
        self._refresh_cache(reg)
        return self._games_cache

    def _aliases(self, reg: dict) -> dict[int, tuple[str, ...]]:
        self._refresh_cache(reg)
        return self._aliases_cache

    def _shortcuts(self, reg: dict) -> list[dict]:
        self._refresh_cache(reg)
        return self._shortcuts_cache

    def _running_game_info(
        self, reg: dict, window: WindowInfo
    ) -> tuple[str, list[str], str] | None:
        """Return (display_name, all_names, target_path) for the active Steam/Non-Steam game."""
        running_appid = int(reg.get("RunningAppID") or 0)
        if running_appid > 0:
            games = self._games(reg)
            entry = games.get(running_appid)
            if entry:
                primary, install_dir = entry
                aliases = self._aliases(reg).get(running_appid, ())
                display = _display_name(primary, aliases)
                return display, [display, primary, *aliases], str(install_dir)
            return "当前游戏", [], ""
        if window.hwnd > 0 and window.exe_path:
            win_exe_norm = os.path.normcase(os.path.normpath(window.exe_path))
            for sc in self._shortcuts(reg):
                sc_exe = sc.get("exe", "")
                if sc_exe and os.path.normcase(os.path.normpath(sc_exe)) == win_exe_norm:
                    return sc["name"], [sc["name"]], sc_exe
        return None

    def probe_context(self, window: WindowInfo) -> ProbeResult:
        reg = self._read_registry()
        steam_exe = self._steam_exe(reg)
        if steam_exe is None:
            return ProbeResult()

        tags = {"steam:installed"}
        facts: dict[str, str] = {}

        exe = window.exe_name.casefold()
        title_cf = (window.title or "").casefold()
        bp_flag = bool(reg.get("BigPictureInForeground"))
        if exe in {"steamwebhelper.exe", "steam.exe"} and (
            "big picture" in title_cf
            or "大屏" in (window.title or "")
            or bp_flag
            or window.is_fullscreen
        ):
            tags.add("steam:big_picture")

        running = self._running_game_info(reg, window)
        if running is not None:
            display, all_names, _ = running
            tags.add("steam:in_game")
            facts["steam.running_game"] = display
            if all_names:
                facts["steam.running_game_aliases"] = "|".join(dict.fromkeys(all_names))

        return ProbeResult(tags=frozenset(tags), facts=facts)

    def accept_match(self, action: str, slots: dict, context: ContextSnapshot) -> bool:
        if action != "close_game":
            return True
        query = str(slots.get("game") or "").strip()
        if not query or query in {"游戏", "当前游戏", "这个游戏", "该游戏"}:
            return True
        candidates: list[str] = []
        raw_aliases = context.facts.get("steam.running_game_aliases", "")
        if raw_aliases:
            candidates.extend(p for p in raw_aliases.split("|") if p)
        running_name = context.facts.get("steam.running_game", "")
        if running_name:
            candidates.append(running_name)
        reg = self._read_registry()
        info = self._running_game_info(reg, context.window)
        if info:
            candidates.extend(info[1])
        return _matches_game_query(query, candidates)

    def _resolve_game_window(
        self,
        reg: dict,
        context: ContextSnapshot,
        os_api: object,
    ) -> WindowInfo | None:
        """Resolve the actual game window; never fall back to unrelated desktop/IDE windows."""
        info = self._running_game_info(reg, context.window)
        target_path = info[2] if info else ""
        if target_path:
            win = context.window
            if win.hwnd > 0 and win.exe_path and (
                _path_under(win.exe_path, target_path)
                or os.path.normcase(os.path.normpath(win.exe_path))
                == os.path.normcase(os.path.normpath(target_path))
            ):
                return win
            finder = getattr(os_api, "find_window_for_path", None)
            if callable(finder):
                found = finder(target_path)
                if found is not None and found.hwnd > 0:
                    return found
            return None
        win = context.window
        if win.hwnd > 0 and win.exe_name.casefold() not in _NON_GAME_EXES and win.is_fullscreen:
            return win
        return None

    def execute(
        self,
        action: str,
        slots: dict,
        context: ContextSnapshot,
        os_api: object,
    ) -> ActionResult:
        reg = self._read_registry()
        steam_exe = self._steam_exe(reg)

        if action == "open_big_picture":
            if steam_exe is None:
                return ActionResult("error", "未检测到本机 Steam 安装")
            ok = os_api.launch([str(steam_exe), "--", "steam://open/bigpicture"])
            return ActionResult(
                "ok" if ok else "error",
                "正在打开 Steam 大屏模式" if ok else "打开 Steam 大屏模式失败",
                verified=None if ok else False,
            )

        if action == "exit_big_picture":
            if steam_exe is None:
                return ActionResult("error", "未检测到本机 Steam 安装")
            ok = os_api.launch([str(steam_exe), "--", "steam://close/bigpicture"])
            return ActionResult(
                "ok" if ok else "error",
                "正在退出 Steam 大屏模式" if ok else "退出 Steam 大屏模式失败",
                verified=None if ok else False,
            )

        if action == "screenshot":
            target_win = self._resolve_game_window(reg, context, os_api)
            if target_win is None:
                return ActionResult("error", "未找到运行中的游戏窗口，无法截图")
            if target_win.is_elevated is True and not self._is_elevated():
                return ActionResult("error", "当前游戏以管理员权限运行，无法发送截图按键")
            focus = getattr(os_api, "focus_window", None)
            if target_win.hwnd > 0 and callable(focus):
                focus(target_win.hwnd)
                time.sleep(0.05)
            raw_key = str(self.config.get("screenshot_key", "f12"))
            key = normalize_key(raw_key) or "f12"
            ok = os_api.send_keys([key], scancode=True)
            return ActionResult(
                "ok" if ok else "error",
                "已截图" if ok else "发送截图按键失败",
                verified=None if ok else False,
            )

        if action == "close_game":
            game = context.facts.get("steam.running_game") or "当前游戏"
            target_win = self._resolve_game_window(reg, context, os_api)
            if target_win is None or target_win.hwnd <= 0:
                return ActionResult("error", f"未找到运行中的游戏窗口《{game}》，未关闭其他窗口")
            if target_win.is_elevated is True and not self._is_elevated():
                return ActionResult("error", f"《{game}》以管理员权限运行，无法关闭窗口")
            ok = os_api.close_window(target_win.hwnd)
            if not ok:
                return ActionResult("error", f"发送关闭请求给《{game}》失败")
            wait_ms = max(0, min(int(self.config.get("close_wait_ms", 800)), 3000))
            deadline = time.monotonic() + wait_ms / 1000.0
            check_running = getattr(os_api, "process_running", None)
            if target_win.pid > 0 and callable(check_running):
                while time.monotonic() < deadline:
                    if not check_running(target_win.pid):
                        return ActionResult("ok", f"已关闭游戏《{game}》", verified=True)
                    time.sleep(0.05)
            return ActionResult(
                "degraded",
                f"已发送关闭请求给《{game}》，请等待游戏保存退出",
                verified=None,
            )

        return ActionResult("blocked", "不支持的 Steam 动作")
