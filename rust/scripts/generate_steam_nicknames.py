#!/usr/bin/env python3
"""Build-time Steam nickname table distillation helper (development only).

Fetches the Steam store search ranking (review count descending, Simplified
Chinese locale), merges a curated LLM-distilled community nickname dictionary,
and emits a compact offline static table:

    crates/va-plugin-steam/data/steam_nicknames.tsv
    appid<TAB>alias1|alias2|alias3

Runtime code embeds this table with `include_str!`; the application itself never
performs network I/O and never overwrites `%LOCALAPPDATA%\\VoiceAssistant\\aliases.json`.
The output is kept below 200 KB by capping to 3200 entries and compacting aliases.
"""

from __future__ import annotations

import html
import json
import re
import sys
import time
import urllib.parse
import urllib.request
from pathlib import Path

TARGET_COUNT = 3200
MAX_ALIASES_PER_GAME = 4
MAX_FILE_BYTES = 200 * 1024

# Curated community Chinese nicknames / abbreviations for popular Steam games.
CURATED: dict[str, list[str]] = {
    "1245620": ["艾尔登法环", "法环", "老头环"],
    "2358720": ["黑神话悟空", "黑神话", "黑猴"],
    "2379780": ["小丑牌"],
    "582010": ["怪物猎人世界", "怪猎世界", "猛汉王"],
    "2246340": ["怪物猎人荒野", "怪猎荒野", "猛汉荒野"],
    "1446780": ["怪物猎人崛起", "怪猎崛起", "猛汉崛起"],
    "367520": ["空洞骑士"],
    "1086940": ["博德之门3", "博德之门", "博德3"],
    "1091500": ["赛博朋克2077", "赛博朋克", "2077"],
    "1174180": ["荒野大镖客2", "大镖客2", "大表哥2"],
    "271590": ["侠盗猎车手5", "给他爱5", "GTA5"],
    "730": ["反恐精英2", "反恐精英", "CS2", "CSGO"],
    "570": ["刀塔2", "刀塔", "Dota2"],
    "578080": ["绝地求生", "吃鸡", "PUBG"],
    "1172470": ["Apex英雄", "派派"],
    "814380": ["只狼", "只狼影逝二度"],
    "292030": ["巫师3", "巫师3狂猎"],
    "413150": ["星露谷物语", "星露谷"],
    "1145360": ["哈迪斯", "黑帝斯"],
    "1623730": ["幻兽帕鲁", "帕鲁"],
    "553850": ["绝地潜兵2", "地狱潜兵2", "绝地潜兵"],
    "431960": ["壁纸引擎", "小红车"],
    "105600": ["泰拉瑞亚"],
    "892970": ["英灵神殿"],
    "252490": ["腐蚀"],
    "239140": ["消逝的光芒"],
    "1237970": ["泰坦陨落2"],
    "990080": ["霍格沃茨之遗", "霍格沃茨"],
    "1593500": ["战神4", "战神"],
    "2322010": ["战神5", "战神诸神黄昏"],
    "1888930": ["最后生还者1", "最后生还者"],
    "2531310": ["最后生还者2"],
    "1817070": ["漫威蜘蛛侠", "蜘蛛侠"],
    "2352100": ["漫威蜘蛛侠2", "蜘蛛侠2"],
    "1551360": ["极限竞速地平线5", "地平线5", "地平线"],
    "534380": ["消逝的光芒2"],
    "379720": ["毁灭战士4", "DOOM"],
    "782330": ["毁灭战士永恒", "DOOM永恒"],
    "2285840": ["毁灭战士黑暗时代"],
    "620": ["传送门2"],
    "400": ["传送门"],
    "220": ["半条命2", "半衰期2"],
    "440": ["军团要塞2", "TF2"],
    "550": ["求生之路2", "L4D2"],
    "359550": ["彩虹六号围攻", "彩六", "R6"],
    "1085660": ["命运2"],
    "588650": ["死亡细胞"],
    "322330": ["饥荒联机版", "饥荒"],
    "219740": ["饥荒"],
    "268910": ["茶杯头"],
    "391540": ["传说之下", "Undertale"],
    "424840": ["小小梦魇"],
    "860510": ["小小梦魇2"],
    "477160": ["人类一败涂地"],
    "264710": ["深海迷航", "美丽水世界"],
    "261550": ["骑马与砍杀2", "骑砍2"],
    "346110": ["方舟生存进化", "方舟"],
    "489830": ["上古卷轴5", "老滚5", "天际"],
    "72850": ["上古卷轴5", "老滚5"],
    "377160": ["辐射4"],
    "1151340": ["辐射76"],
    "22380": ["辐射新维加斯", "新维加斯"],
    "108600": ["僵尸毁灭工程", "僵毁"],
    "294100": ["环世界", "边缘世界"],
    "427520": ["异星工厂", "工厂"],
    "526870": ["幸福工厂"],
    "1366540": ["戴森球计划"],
    "289070": ["文明6", "文明"],
    "8930": ["文明5", "文明"],
    "236850": ["欧陆风云4", "欧陆4"],
    "394360": ["钢铁雄心4", "钢4"],
    "281990": ["群星"],
    "1158310": ["十字军之王3", "王国风云3", "CK3"],
    "255710": ["都市天际线", "天际线"],
    "949230": ["都市天际线2"],
    "1066780": ["动物园之星"],
    "1172380": ["星球大战绝地陨落的武士团", "星战武士团"],
    "1904540": ["星球大战绝地幸存者", "星战幸存者"],
    "230410": ["星际战甲", "Warframe"],
    "1203220": ["永劫无间", "永劫"],
    "1097150": ["糖豆人"],
    "1966720": ["致命公司", "Lethal Company"],
    "739630": ["幽灵行者"],
    "548430": ["深岩银河"],
    "1003590": ["恐鬼症"],
    "1426210": ["双人成行", "双人"],
    "1222670": ["模拟人生4", "模拟人生"],
    "1364780": ["街头霸王6", "街霸6"],
    "310950": ["街头霸王5", "街霸5"],
    "238960": ["流放之路"],
    "435150": ["神界原罪2", "神界原罪"],
    "374320": ["黑暗之魂3", "黑魂3"],
    "570940": ["黑暗之魂重制版", "黑魂1"],
    "236430": ["黑暗之魂2", "黑魂2"],
    "335300": ["黑暗之魂2原罪学者"],
    "211420": ["黑暗之魂1", "黑魂1"],
    "1466860": ["全面战争战锤3", "锤3"],
    "364360": ["全面战争战锤", "锤1"],
    "1142710": ["全面战争战锤2", "锤2"],
    "214950": ["全面战争罗马2", "罗马2"],
    "4700": ["全面战争幕府将军2", "幕府2"],
    "1295660": ["帝国时代4"],
    "813780": ["帝国时代2决定版"],
    "933110": ["帝国时代3决定版"],
    "1794680": ["吸血鬼幸存者"],
    "646570": ["杀戮尖塔"],
    "1238840": ["战地1"],
    "1238810": ["战地5", "战地V"],
    "1517290": ["战地2042"],
    "1172620": ["盗贼之海", "盗海"],
    "813780": ["帝国时代2决定版"],
}

ITEM_RE = re.compile(
    r'data-ds-appid="(\d+)".*?<span class="title">(.*?)</span>',
    re.DOTALL,
)


def fetch_ranked_games(target: int) -> list[tuple[str, str]]:
    results: list[tuple[str, str]] = []
    seen: set[str] = set()
    page_size = 100
    start = 0
    headers = {
        "User-Agent": (
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) "
            "AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0 Safari/537.36"
        ),
        "Accept-Language": "zh-CN,zh;q=0.9",
    }
    while len(results) < target and start < target * 2:
        params = urllib.parse.urlencode(
            {
                "query": "",
                "start": start,
                "count": page_size,
                "dynamic_data": "",
                "sort_by": "Reviews_DESC",
                "snr": "1_5_9__205",
                "infinite": 1,
                "cc": "cn",
                "l": "schinese",
            }
        )
        url = f"https://store.steampowered.com/search/results/?{params}"
        req = urllib.request.Request(url, headers=headers)
        with urllib.request.urlopen(req, timeout=30) as resp:
            raw = resp.read().decode("utf-8", "replace")
        try:
            payload = json.loads(raw)
        except json.JSONDecodeError:
            break
        text = payload.get("results_html", "")
        found = 0
        for appid, raw_title in ITEM_RE.findall(text):
            title = html.unescape(re.sub(r"<[^>]+>", "", raw_title)).strip()
            if not appid.isdigit() or not title:
                continue
            if appid in seen:
                continue
            seen.add(appid)
            results.append((appid, title))
            found += 1
            if len(results) >= target:
                break
        if found == 0:
            break
        start += page_size
        time.sleep(0.4)
    return results


def main() -> int:
    out_path = (
        Path(__file__).resolve().parent.parent
        / "crates/va-plugin-steam/data/steam_nicknames.tsv"
    )
    ranked = fetch_ranked_games(TARGET_COUNT)
    if len(ranked) < 3000:
        print(f"warning: fetched only {len(ranked)} ranked games", file=sys.stderr)

    entries: dict[str, list[str]] = {}
    for appid, aliases in CURATED.items():
        entries[appid] = list(aliases)
    for appid, official in ranked:
        existing = entries.setdefault(appid, [])
        if official and official not in existing:
            existing.append(official)
        if len(entries) >= TARGET_COUNT:
            break

    rows: list[str] = []
    for appid, raw_aliases in entries.items():
        aliases: list[str] = []
        for alias in raw_aliases:
            clean = alias.replace("\t", " ").replace("|", "/").replace("\n", " ").strip()
            if clean and clean not in aliases:
                aliases.append(clean)
        aliases = aliases[:MAX_ALIASES_PER_GAME]
        if aliases:
            rows.append(f"{appid}\t{'|'.join(aliases)}")

    content = "\n".join(rows) + "\n"
    while len(content.encode("utf-8")) > MAX_FILE_BYTES and len(rows) > 3000:
        rows.pop()
        content = "\n".join(rows) + "\n"

    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(content, encoding="utf-8", newline="\n")
    print(
        f"wrote {len(rows)} entries, {len(content.encode('utf-8'))} bytes -> {out_path}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
