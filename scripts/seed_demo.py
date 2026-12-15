#!/usr/bin/env python3
"""Seed a self-contained, zero-personal-data demo archive for wx-db Web UI styling & QA.

Covers every rich message type supported by `src/wechat/rich.rs` and every Web UI route:
  - Plain text, reply/quote (49,57), image + OCR + repeated same-image (3,0),
    playable WAV voice + Whisper transcript segments (34,0), video + cover (43,0),
    archived sticker (47,0), PDF/XLSX/ZIP files (49,6), location (48,0),
    live location share (49,17), personal & WeCom contact cards (42,0 / 66,0),
    mini-program (49,33), Channels video & live (49,51 / 49,63), article card (49,5),
    music card (49,3), merged forward (49,19), transfers (49,2000), red packets (49,2001),
    group announcement (49,87), WeChat gift (49,124), VoIP call (50,0),
    recalled message, system & pat notices (10000 / 10002), notes & tags.
  - Multi-kind rooms (group / person / biz / service), multi-month history for the
    12-month search histogram, saved searches with +N badges, cross-year Moments,
    all 5 article capture states, 2-month WeChat Pay CSV ledger statements,
    emoticon packages, friend requests, and group solitaires.
"""

import argparse
import hashlib
import json
import math
import os
import shutil
import sqlite3
import struct
import subprocess
import sys
import zlib


def make_png(w: int, h: int, rgb_fn) -> bytes:
    raw = bytearray()
    for y in range(h):
        raw.append(0)
        for x in range(w):
            r, g, b = rgb_fn(x, y)
            raw.extend(
                (
                    max(0, min(255, int(r))),
                    max(0, min(255, int(g))),
                    max(0, min(255, int(b))),
                )
            )

    def chunk(tag: bytes, data: bytes) -> bytes:
        return (
            struct.pack(">I", len(data))
            + tag
            + data
            + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
        )

    ihdr = struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", zlib.compress(bytes(raw), 6))
        + chunk(b"IEND", b"")
    )


def make_wav(duration_sec: float = 6.0, base_freq: float = 260.0) -> bytes:
    sr = 16000
    n = int(sr * duration_sec)
    samples = bytearray()
    notes = [261.63, 329.63, 392.00, 523.25]
    for i in range(n):
        t = i / sr
        freq = notes[int(t / 1.5) % len(notes)] * (base_freq / 260.0)
        env = 0.25 * (0.6 + 0.4 * math.sin(2 * math.pi * 2.0 * t)) * math.exp(-0.25 * (t % 1.5))
        val = int(max(-32767, min(32767, 32767 * env * math.sin(2 * math.pi * freq * t))))
        samples.extend(struct.pack("<h", val))
    data_size = len(samples)
    header = struct.pack(
        "<4sI4s4sIHHIIHH4sI",
        b"RIFF",
        36 + data_size,
        b"WAVE",
        b"fmt ",
        16,
        1,
        1,
        sr,
        sr * 2,
        2,
        16,
        b"data",
        data_size,
    )
    return header + bytes(samples)


def put_obj(root: str, data: bytes) -> tuple[str, int]:
    sha = hashlib.sha256(data).hexdigest()
    shard = os.path.join(root, "objects", sha[:2])
    os.makedirs(shard, exist_ok=True)
    with open(os.path.join(shard, sha), "wb") as f:
        f.write(data)
    return sha, len(data)


def msg(
    room,
    srv_id,
    sender,
    mtype,
    stype,
    ts,
    seq,
    text,
    *,
    outgoing=False,
    recalled=False,
    reply_to=None,
    fwd=None,
    raw="{}",
    atts=None,
):
    return {
        "kind": "message",
        "msg_key": f"srv:{room}:{srv_id}",
        "room_id": room,
        "sender": sender,
        "server_id": srv_id,
        "msg_type": mtype,
        "sub_type": stype,
        "sent_ts": ts,
        "sort_seq": seq,
        "outgoing": outgoing,
        "recalled": recalled,
        "text": text,
        "reply_to_key": reply_to,
        "forwarded_json": json.dumps(fwd, ensure_ascii=False) if fwd is not None else None,
        "raw_json": raw if isinstance(raw, str) else json.dumps(raw, ensure_ascii=False),
        "attachments": atts or [],
    }


def seed(root: str, bin_path: str) -> None:
    if os.path.exists(root):
        shutil.rmtree(root)
    subprocess.run([bin_path, "--root", root, "init", "--account", "wxid_me"], check=True)

    imgs = [
        put_obj(root, make_png(360, 240, lambda x, y: (14 + x * 0.12, 92 + y * 0.35, 68 + (x + y) * 0.08))),
        put_obj(root, make_png(320, 240, lambda x, y: (238 - y * 0.25, 224 - x * 0.14, 198 - y * 0.2))),
        put_obj(root, make_png(280, 280, lambda x, y: (242, 240, 234) if (x % 28 > 3 and y % 22 > 3) else (190, 190, 184))),
        put_obj(root, make_png(300, 200, lambda x, y: (44 + x * 0.22, 66 + y * 0.28, 108 + x * 0.15))),
        put_obj(root, make_png(260, 260, lambda x, y: (182 - y * 0.2, 74 + x * 0.12, 52 + y * 0.1))),
        put_obj(root, make_png(240, 240, lambda x, y: (32 + y * 0.15, 34 + x * 0.15, 32 + y * 0.12))),
        put_obj(root, make_png(128, 128, lambda x, y: (10, 125, 79) if ((x - 64) ** 2 + (y - 64) ** 2) < 42 ** 2 else (247, 247, 245))),
        put_obj(root, make_png(128, 128, lambda x, y: (180, 68, 43) if abs(x - 64) + abs(y - 64) < 44 else (247, 247, 245))),
        put_obj(root, make_png(128, 128, lambda x, y: (17, 17, 16) if (28 < x < 100 and 28 < y < 100) else (227, 240, 232))),
    ]
    av_lzx = put_obj(root, make_png(96, 96, lambda x, y: (14, 125, 79) if y < 56 else (227, 240, 232)))
    av_cyz = put_obj(root, make_png(96, 96, lambda x, y: (36, 80, 122) if x < 54 else (227, 236, 246)))
    av_grp = put_obj(root, make_png(96, 96, lambda x, y: (17, 17, 16) if (x + y) % 24 < 12 else (60, 60, 56)))

    wav1 = put_obj(root, make_wav(7.5, 260.0))
    wav2 = put_obj(root, make_wav(5.0, 330.0))
    pdf1 = put_obj(root, b"%PDF-1.4\n% BeiGaoFeng Trail & Gear Checklist\n")
    xlsx1 = put_obj(root, b"PK\x03\x04demo-aa-budget-2026.xlsx")
    zip1 = put_obj(root, b"PK\x03\x04demo-gpx-tracks-hangzhou.zip")
    vid_dummy = put_obj(root, b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom")

    art1_html = (
        '<!doctype html><html><body><div id="js_content">'
        '<h2>一、经典灵隐—北高峰环线</h2>'
        '<p>从灵隐寺外围沿韬光古道拾级而上，沿途竹林幽深、石阶平缓，约 45 分钟可抵北高峰山顶观景台。</p>'
        '<blockquote>建议早上七点前出发，既能看到西湖晨雾，也能避开节假日缆车人流。</blockquote>'
        '<img data-src="https://mmbiz.qpic.cn/trail-mist.png">'
        '<h2>二、装备与补给建议</h2>'
        '<p>冬季山脊风速较大，务必准备防风软壳、抓绒中间层、500ml 以上保温杯以及防滑徒步鞋。</p>'
        '<img data-src="https://mmbiz.qpic.cn/trail-sunrise.png">'
        '</div></body></html>'
    ).encode("utf-8")
    sha_art1, len_art1 = put_obj(root, art1_html)

    art2_html = (
        '<!doctype html><html><body><div id="js_content">'
        '<h2>三层穿衣原则</h2>'
        '<p>基础层排汗快干（美利奴羊毛或化纤）、中间层静态保暖（P棉或轻羽绒）、外层防风防雨。</p>'
        '<img data-src="https://mmbiz.qpic.cn/missing-img-1.png">'
        '<img data-src="https://mmbiz.qpic.cn/missing-img-2.png">'
        '</div></body></html>'
    ).encode("utf-8")
    sha_art2, len_art2 = put_obj(root, art2_html)

    records = []
    for sha, sz in imgs + [av_lzx, av_cyz, av_grp]:
        records.append({"kind": "blob", "sha256": sha, "bytes": sz, "mime": "image/png", "media_kind": "image", "status": "present"})
    for sha, sz in [wav1, wav2]:
        records.append({"kind": "blob", "sha256": sha, "bytes": sz, "mime": "audio/wav", "media_kind": "voice", "status": "present"})
    records.append({"kind": "blob", "sha256": pdf1[0], "bytes": pdf1[1], "mime": "application/pdf", "media_kind": "file", "status": "present"})
    records.append({"kind": "blob", "sha256": xlsx1[0], "bytes": xlsx1[1], "mime": "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet", "media_kind": "file", "status": "present"})
    records.append({"kind": "blob", "sha256": zip1[0], "bytes": zip1[1], "mime": "application/zip", "media_kind": "file", "status": "present"})
    records.append({"kind": "blob", "sha256": vid_dummy[0], "bytes": vid_dummy[1], "mime": "video/mp4", "media_kind": "video", "status": "present"})
    records.append({"kind": "blob", "sha256": sha_art1, "bytes": len_art1, "mime": "text/html", "media_kind": "html", "status": "present"})
    records.append({"kind": "blob", "sha256": sha_art2, "bytes": len_art2, "mime": "text/html", "media_kind": "html", "status": "present"})

    records.extend([
        {"kind": "contact", "handle": "wxid_lzx", "contact_kind": "person", "nickname": "知夏", "remark": "林知夏", "alias_id": "lin_zhixia", "avatar_sha256": av_lzx[0], "region": "浙江 杭州", "signature": "周末去山里吹风", "labels_json": json.dumps(["徒步", "摄影"]), "pinned_ts": 1797280000},
        {"kind": "contact", "handle": "wxid_cyz", "contact_kind": "person", "nickname": "陈一舟", "alias_id": "yizhou_c", "avatar_sha256": av_cyz[0], "region": "上海", "signature": "咖啡、胶片与公路车", "labels_json": json.dumps(["摄影", "同事"])},
        {"kind": "contact", "handle": "wxid_wk", "contact_kind": "person", "nickname": "王可", "alias_id": "wangke_gear", "region": "浙江 杭州", "signature": "轻量化装备党", "labels_json": json.dumps(["徒步"])},
        {"kind": "contact", "handle": "wxid_zy", "contact_kind": "person", "nickname": "周屿", "region": "江苏 苏州", "signature": "山野慢跑"},
        {"kind": "contact", "handle": "wxid_mom", "contact_kind": "person", "nickname": "老妈", "remark": "妈妈", "region": "江苏 南京", "labels_json": json.dumps(["家人"])},
        {"kind": "contact", "handle": "hike@chatroom", "contact_kind": "group", "nickname": "周末徒步小分队", "avatar_sha256": av_grp[0], "owner": "wxid_lzx", "announcement": "周日 06:40 灵隐公交站集合，带头灯、保温杯与雨衣。", "pinned_ts": 1797300000},
        {"kind": "contact", "handle": "design@chatroom", "contact_kind": "group", "nickname": "产品与视觉周会", "owner": "wxid_cyz", "announcement": "每周四下午三点同步设计稿与接口进度。"},
        {"kind": "contact", "handle": "gh_trail", "contact_kind": "biz", "nickname": "山野笔记", "signature": "江南山野路线、轨迹与离线攻略"},
        {"kind": "contact", "handle": "gh_craft", "contact_kind": "biz", "nickname": "数字工艺局", "signature": "本地优先软件与交互动效研究"},
        {"kind": "contact", "handle": "filehelper", "contact_kind": "service", "nickname": "文件传输助手", "signature": "跨设备文件与发票临时中转"},
        {"kind": "room_members", "room_id": "hike@chatroom", "members": [["wxid_lzx", "领队知夏"], ["wxid_cyz", "胶片一舟"], ["wxid_wk", "装备官王可"], ["wxid_zy", "周屿"], ["wxid_me", "我"]]},
        {"kind": "room_members", "room_id": "design@chatroom", "members": [["wxid_cyz", "陈一舟"], ["wxid_lzx", "林知夏"], ["wxid_me", "我"]]},
    ])

    base_day1 = 1797123600
    base_day2 = 1797210000
    base_day3 = 1797296400

    records.extend([
        msg("hike@chatroom", 101, "wxid_lzx", 10000, 0, base_day1, 1, '"王可"邀请"周屿"加入了群聊'),
        msg("hike@chatroom", 102, "wxid_lzx", 49, 87, base_day1 + 120, 2, "[群公告] 周日 06:40 灵隐公交站集合，带头灯、防风壳和热姜茶，全长 6.2 km。"),
        msg("hike@chatroom", 103, "wxid_lzx", 1, 0, base_day1 + 300, 3, "早！周日北高峰路线确认一下：灵隐寺 → 韬光古道 → 北高峰 → 老和山，沿途补给点只有韬光寺茶室。"),
        msg("hike@chatroom", 104, "wxid_cyz", 49, 57, base_day1 + 420, 4, "收到，我早上六点二十就到灵隐站等大家，顺便带三脚架拍云海。", reply_to="srv:hike@chatroom:103"),
        msg("hike@chatroom", 105, "wxid_cyz", 3, 0, base_day1 + 600, 5, "", atts=[
            {"slot": "0", "role": "image", "quality": "original", "blob_sha256": imgs[0][0], "thumb_sha256": imgs[0][0], "width": 360, "height": 240}
        ]),
        msg("hike@chatroom", 106, "wxid_lzx", 34, 0, base_day1 + 780, 6, "", atts=[
            {"slot": "0", "role": "voice", "quality": "original", "blob_sha256": wav1[0], "duration_ms": 7500}
        ]),
        msg("hike@chatroom", 107, "wxid_zy", 43, 0, base_day1 + 960, 7, "", atts=[
            {"slot": "0", "role": "video", "quality": "original", "blob_sha256": vid_dummy[0], "thumb_sha256": imgs[1][0], "duration_ms": 14200, "width": 1280, "height": 720}
        ]),
        msg("hike@chatroom", 108, "wxid_wk", 47, 0, base_day1 + 1080, 8, "[表情: 冲鸭]", raw={"md5": "demo_sticker_1", "content": '<msg><emoji md5="demo_sticker_1"/></msg>'}),
        msg("hike@chatroom", 109, "wxid_wk", 49, 6, base_day1 + 1260, 9, "", atts=[
            {"slot": "0", "role": "file", "quality": "original", "blob_sha256": pdf1[0], "filename": "北高峰徒步轨迹与装备清单.pdf"}
        ]),
        msg("hike@chatroom", 110, "wxid_lzx", 48, 0, base_day1 + 1440, 10, "[位置] 灵隐寺飞来峰景区北门 (杭州市西湖区灵隐路法云弄1号)"),
        msg("hike@chatroom", 111, "wxid_wk", 49, 17, base_day1 + 1560, 11, "[位置共享] 灵隐公交站集合点"),
        msg("hike@chatroom", 112, "wxid_wk", 42, 0, base_day2, 12, "[名片] 陆明远（北高峰民宿老板）"),
        msg("hike@chatroom", 113, "wxid_wk", 66, 0, base_day2 + 90, 13, "[企业微信名片] 孙工 · 轻量化户外装备维修"),
        msg("hike@chatroom", 114, "wxid_lzx", 49, 33, base_day2 + 240, 14, "[小程序] 两步路户外助手 · 灵隐—韬光—北高峰 6.2km 环线轨迹"),
        msg("hike@chatroom", 115, "wxid_cyz", 49, 51, base_day2 + 420, 15, "[视频号] 航拍杭州北高峰冬日日出云海 · 山野摄影志"),
        msg("hike@chatroom", 116, "wxid_zy", 49, 63, base_day2 + 540, 16, "[视频号直播] 西湖群山清晨慢直播"),
        msg("hike@chatroom", 117, "wxid_lzx", 49, 5, base_day2 + 720, 17, "杭州西湖群山十条经典徒步线路"),
        msg("hike@chatroom", 118, "wxid_cyz", 49, 3, base_day2 + 840, 18, "[音乐] 山海 - 草东没有派对"),
        msg("hike@chatroom", 119, "wxid_cyz", 49, 19, base_day2 + 1020, 19, "北高峰看日出完整攻略", fwd=[
            {"sender": "林知夏", "time": "21:10", "text": "山顶风大，带抓绒和防风软壳，手套最好也带上"},
            {"sender": "王可", "time": "21:12", "text": "头灯电量提前充满，我多带两套备用 18650 电池"},
            {"sender": "陈一舟", "time": "21:15", "text": "我带 1L 保温壶装热姜茶，山顶分着喝"},
            {"sender": "周屿", "time": "21:18", "text": "下山走老和山脊线可以直接去浙大玉泉吃拌川"},
        ]),
        msg("hike@chatroom", 120, "wxid_lzx", 49, 2000, base_day3, 20, "[发起转账 ¥86.00] 门票与大巴 AA", raw={
            "content": "<msg><appmsg><type>2000</type><wcpayinfo><feedesc>￥86.00</feedesc><pay_memo>门票与大巴 AA</pay_memo><paysubtype>1</paysubtype><transferid>tr_demo_1</transferid></wcpayinfo></appmsg></msg>"
        }),
        msg("hike@chatroom", 121, "wxid_me", 49, 2001, base_day3 + 180, 21, "[微信红包] 登顶奖励，人人有份", outgoing=True, raw={
            "content": "<msg><appmsg><type>2001</type><wcpayinfo><sendertitle>登顶奖励，人人有份</sendertitle></wcpayinfo></appmsg></msg>"
        }),
        msg("hike@chatroom", 122, "wxid_lzx", 49, 124, base_day3 + 360, 22, "[微信礼物] 送大家一盒明前西湖龙井，下山泡着喝"),
        msg("hike@chatroom", 123, "wxid_me", 50, 0, base_day3 + 520, 23, "[语音/视频通话] 群语音通话 14:22", outgoing=True),
        msg("hike@chatroom", 124, "wxid_wk", 1, 0, base_day3 + 640, 24, "糟糕我把备用登山杖忘在地铁站储物柜了（已找回）", recalled=True),
        msg("hike@chatroom", 125, "wxid_me", 10002, 0, base_day3 + 700, 25, '你拍了拍"林知夏"的肩膀', outgoing=True),
        msg("hike@chatroom", 126, "wxid_me", 49, 6, base_day3 + 820, 26, "", outgoing=True, atts=[
            {"slot": "0", "role": "file", "quality": "original", "blob_sha256": xlsx1[0], "filename": "2026-12-北高峰AA费用明细.xlsx"}
        ]),
    ])

    records.extend([
        msg("wxid_lzx", 201, "wxid_lzx", 1, 0, 1770000000, 1, "二月份去莫干山走竹林古道，北高峰可以放春天。"),
        msg("wxid_lzx", 202, "wxid_me", 1, 0, 1775500000, 2, "清明假期整理了一批北高峰路线和西湖十景的照片。", outgoing=True),
        msg("wxid_lzx", 203, "wxid_lzx", 1, 0, 1781200000, 3, "六月梅雨季去九溪十八涧玩水太舒服了。"),
        msg("wxid_lzx", 204, "wxid_lzx", 1, 0, 1789200000, 4, "九月秋高气爽，准备重启北高峰清晨看日出计划。"),
        msg("wxid_lzx", 205, "wxid_me", 49, 2000, 1794200000, 5, "[发起转账 ¥240.00] 冲锋衣拼单尾款", outgoing=True, raw={
            "content": "<msg><appmsg><type>2000</type><wcpayinfo><feedesc>￥240.00</feedesc><pay_memo>冲锋衣拼单尾款</pay_memo><paysubtype>1</paysubtype><transferid>tr_demo_2</transferid></wcpayinfo></appmsg></msg>"
        }),
        msg("wxid_lzx", 206, "wxid_lzx", 49, 2001, 1796600000, 6, "[微信红包] 辛苦整理轨迹，喝杯热美式", raw={
            "content": "<msg><appmsg><type>2001</type><wcpayinfo><sendertitle>辛苦整理轨迹，喝杯热美式</sendertitle></wcpayinfo></appmsg></msg>"
        }),
        msg("wxid_lzx", 207, "wxid_lzx", 3, 0, base_day3 + 1200, 7, "", atts=[
            {"slot": "0", "role": "image", "quality": "original", "blob_sha256": imgs[0][0], "thumb_sha256": imgs[0][0], "width": 360, "height": 240}
        ]),
        msg("wxid_lzx", 208, "wxid_lzx", 34, 0, base_day3 + 1320, 8, "", atts=[
            {"slot": "0", "role": "voice", "quality": "original", "blob_sha256": wav2[0], "duration_ms": 5000}
        ]),
        msg("design@chatroom", 301, "wxid_cyz", 1, 0, 1791000000, 1, "新版墨白档案的液态玻璃透镜和灵动岛动效已经对齐，大家过一下。"),
        msg("design@chatroom", 302, "wxid_me", 3, 0, 1795000000, 2, "", outgoing=True, atts=[
            {"slot": "0", "role": "image", "quality": "original", "blob_sha256": imgs[2][0], "thumb_sha256": imgs[2][0], "width": 280, "height": 280}
        ]),
        msg("design@chatroom", 303, "wxid_cyz", 49, 2000, 1796100000, 3, "[发起转账 ¥120.00] 聚餐多转退回", raw={
            "content": "<msg><appmsg><type>2000</type><wcpayinfo><feedesc>￥120.00</feedesc><pay_memo>聚餐多转退回</pay_memo><paysubtype>4</paysubtype><transferid>tr_demo_3</transferid></wcpayinfo></appmsg></msg>"
        }),
        msg("design@chatroom", 304, "wxid_cyz", 49, 2001, 1796200000, 4, "[微信红包] 版本上线大吉", raw={
            "content": "<msg><appmsg><type>2001</type><wcpayinfo><sendertitle>版本上线大吉</sendertitle></wcpayinfo></appmsg></msg>"
        }),
        msg("wxid_mom", 401, "wxid_mom", 1, 0, 1796800000, 1, "周末去爬北高峰注意保暖，早上山里温度低，记得吃早饭。"),
        msg("wxid_mom", 402, "wxid_mom", 34, 0, 1796800120, 2, "", atts=[
            {"slot": "0", "role": "voice", "quality": "original", "blob_sha256": wav2[0], "duration_ms": 5000}
        ]),
        msg("filehelper", 501, "wxid_me", 49, 6, 1796900000, 1, "", outgoing=True, atts=[
            {"slot": "0", "role": "file", "quality": "original", "blob_sha256": zip1[0], "filename": "杭州西湖群山GPX轨迹合集.zip"}
        ]),
        msg("filehelper", 502, "wxid_me", 3, 0, 1796950000, 2, "", outgoing=True, atts=[
            {"slot": "0", "role": "image", "quality": "original", "blob_sha256": imgs[2][0], "thumb_sha256": imgs[2][0], "width": 280, "height": 280}
        ]),
        msg("gh_trail", 601, "gh_trail", 49, 5, 1796500000, 1, "杭州西湖群山十条经典徒步线路"),
        msg("gh_trail", 602, "gh_trail", 49, 5, 1796000000, 2, "冬季轻量化徒步分层穿衣指南"),
    ])

    records.extend([
        {"kind": "transfer", "transfer_id": "tr_demo_1", "transfer_kind": "transfer", "room_id": "hike@chatroom", "payer": "wxid_lzx", "receiver": "wxid_me", "server_id": 120, "status_code": 3, "begin_ts": base_day3},
        {"kind": "transfer", "transfer_id": "tr_demo_2", "transfer_kind": "transfer", "room_id": "wxid_lzx", "payer": "wxid_me", "receiver": "wxid_lzx", "server_id": 205, "status_code": 3, "begin_ts": 1794200000},
        {"kind": "transfer", "transfer_id": "tr_demo_3", "transfer_kind": "transfer", "room_id": "design@chatroom", "payer": "wxid_cyz", "receiver": "wxid_me", "server_id": 303, "status_code": 4, "begin_ts": 1796100000},
        {"kind": "transfer", "transfer_id": "rp_demo_1", "transfer_kind": "red_envelope", "room_id": "hike@chatroom", "payer": "wxid_me", "server_id": 121, "status_code": 3, "begin_ts": base_day3 + 180},
        {"kind": "transfer", "transfer_id": "rp_demo_2", "transfer_kind": "red_envelope", "room_id": "wxid_lzx", "payer": "wxid_lzx", "receiver": "wxid_me", "server_id": 206, "status_code": 2, "begin_ts": 1796600000},
        {"kind": "transfer", "transfer_id": "rp_demo_3", "transfer_kind": "red_envelope", "room_id": "design@chatroom", "payer": "wxid_cyz", "server_id": 304, "status_code": 4, "begin_ts": 1796200000},
    ])

    records.extend([
        {
            "kind": "moment", "tid": "mom_2026_1", "author": "wxid_lzx", "posted_ts": base_day3 + 3600,
            "text": "周日清晨的北高峰云海，走完韬光古道刚好赶上第一缕阳光。山顶喝一口热姜茶整个人都醒了。",
            "location": "杭州 · 北高峰",
            "media_json": json.dumps([
                {"kind": "image", "blob_sha256": imgs[0][0]},
                {"kind": "image", "blob_sha256": imgs[1][0]},
                {"kind": "image", "blob_sha256": imgs[3][0]},
                {"kind": "image", "blob_sha256": imgs[4][0]},
            ]),
            "likes_json": json.dumps(["wxid_cyz", "wxid_wk", "wxid_zy", "wxid_me"]),
            "comments_json": json.dumps([
                {"username": "wxid_cyz", "content": "这组光影层次太绝了，明天把胶片扫描版也发群里", "ts": base_day3 + 4200},
                {"username": "wxid_lzx", "reply_to": "wxid_cyz", "content": "等你出片！记得带原图", "ts": base_day3 + 4500},
            ]),
            "raw_xml": "<TimelineObject/>",
        },
        {
            "kind": "moment", "tid": "mom_2026_2", "author": "wxid_cyz", "posted_ts": 1792000000,
            "text": "秋分后的西湖晚霞，带 35mm 定焦沿孤山慢慢走了一圈。",
            "location": "杭州 · 孤山公园",
            "link_title": "杭州西湖群山十条经典徒步线路",
            "link_url": "https://mp.weixin.qq.com/s/demo-trail-1",
            "media_json": json.dumps([{"kind": "image", "blob_sha256": imgs[5][0]}]),
            "likes_json": json.dumps(["wxid_lzx", "wxid_me"]),
            "comments_json": json.dumps([{"username": "wxid_wk", "content": "黑白胶片质感很稳", "ts": 1792003600}]),
            "raw_xml": "<TimelineObject/>",
        },
        {
            "kind": "moment", "tid": "mom_2025_1", "author": "wxid_wk", "posted_ts": 1762000000,
            "text": "去年的秋日红枫古道，今年准备再刷一遍十里琅珰。",
            "location": "杭州 · 十里琅珰",
            "media_json": json.dumps([{"kind": "image", "blob_sha256": imgs[4][0]}, {"kind": "image", "blob_sha256": imgs[1][0]}]),
            "likes_json": json.dumps(["wxid_lzx"]),
            "comments_json": json.dumps([]),
            "raw_xml": "<TimelineObject/>",
        },
        {"kind": "moment_notification", "local_id": 1, "feed_id": "mom_2026_1", "notif_type": 2, "ts": base_day3 + 4200, "from_user": "wxid_cyz", "from_nick": "陈一舟", "content": "这组光影层次太绝了，明天把胶片扫描版也发群里"},
        {"kind": "moment_notification", "local_id": 2, "feed_id": "mom_2026_1", "notif_type": 1, "ts": base_day3 + 4100, "from_user": "wxid_wk", "from_nick": "王可", "content": ""},
        {"kind": "moment_notification", "local_id": 3, "feed_id": "mom_2026_1", "notif_type": 2, "ts": base_day3 + 4500, "from_user": "wxid_lzx", "from_nick": "林知夏", "to_user": "wxid_cyz", "to_nick": "陈一舟", "content": "等你出片！记得带原图"},
        {"kind": "moment_notification", "local_id": 4, "feed_id": "mom_2026_2", "notif_type": 2, "ts": 1792003600, "from_user": "wxid_wk", "from_nick": "王可", "content": "黑白胶片质感很稳"},
    ])

    records.extend([
        {
            "kind": "article", "canonical_key": "mp:demo:trail-1", "publisher_id": "gh_trail", "publisher_name": "山野笔记",
            "title": "杭州西湖群山十条经典徒步线路", "author": "阿树", "published_ts": 1796500000,
            "canonical_url": "https://mp.weixin.qq.com/s/demo-trail-1", "capture_state": "complete",
            "html_sha256": sha_art1,
            "body_text": "从灵隐寺外围沿韬光古道拾级而上，约 45 分钟可抵北高峰山顶观景台。冬季山脊风速较大，建议准备防风软壳与保温杯。",
            "assets": {"https://mmbiz.qpic.cn/trail-mist.png": imgs[0][0], "https://mmbiz.qpic.cn/trail-sunrise.png": imgs[1][0]},
            "ref_msg_key": "srv:hike@chatroom:117", "ref_item_index": 0,
        },
        {
            "kind": "article", "canonical_key": "mp:demo:trail-2", "publisher_id": "gh_trail", "publisher_name": "山野笔记",
            "title": "冬季轻量化徒步分层穿衣指南", "author": "阿树", "published_ts": 1796000000,
            "canonical_url": "https://mp.weixin.qq.com/s/demo-trail-2", "capture_state": "partial",
            "html_sha256": sha_art2,
            "body_text": "基础层排汗快干、中间层静态保暖、外层防风防雨。",
            "assets": {},
            "ref_msg_key": "srv:gh_trail:602", "ref_item_index": 0,
        },
        {
            "kind": "article", "canonical_key": "mp:demo:craft-1", "publisher_id": "gh_craft", "publisher_name": "数字工艺局",
            "title": "本地优先个人档案的光学动效与排版细节", "author": "季言", "published_ts": 1796800000,
            "canonical_url": "https://mp.weixin.qq.com/s/demo-craft-1", "capture_state": "pending",
            "body_text": "等待离线抓取正文中。",
        },
        {
            "kind": "article", "canonical_key": "mp:demo:trail-3", "publisher_id": "gh_trail", "publisher_name": "山野笔记",
            "title": "浙江秋季红枫古道完全地图", "author": "阿树", "published_ts": 1794000000,
            "canonical_url": "https://mp.weixin.qq.com/s/demo-trail-3", "capture_state": "blocked",
            "body_text": "",
        },
        {
            "kind": "article", "canonical_key": "mp:demo:old-1", "publisher_id": "gh_trail", "publisher_name": "山野笔记",
            "title": "2024 浙西天目山穿越实录（原文已删）", "author": "阿树", "published_ts": 1730000000,
            "canonical_url": "https://mp.weixin.qq.com/s/demo-old-1", "capture_state": "deleted",
            "body_text": "",
        },
    ])

    records.extend([
        {"kind": "emoticon_package", "package_id": "pkg_hike", "name": "山野小熊日常", "author": "墨白插画", "install_ts": 1790000000},
        {"kind": "emoticon", "md5": "demo_sticker_1", "package_id": "pkg_hike", "caption": "冲鸭", "emoticon_type": 1, "blob_sha256": imgs[6][0]},
        {"kind": "emoticon", "md5": "demo_sticker_2", "package_id": "pkg_hike", "caption": "收到", "emoticon_type": 1, "blob_sha256": imgs[7][0]},
        {"kind": "emoticon", "md5": "demo_sticker_3", "package_id": "pkg_hike", "caption": "喝茶", "emoticon_type": 1, "blob_sha256": imgs[8][0]},
        {"kind": "friend_request", "username": "wxid_zy", "req_type": 1, "ts": base_day1 - 3600, "content": "你好，我是徒步群的周屿，想加你好友交流路线", "is_sender": False, "scene": 14},
        {"kind": "friend_request", "username": "wxid_wk", "req_type": 1, "ts": 1785000000, "content": "我是王可，发你一份轻量化装备表", "is_sender": False, "scene": 14},
        {"kind": "solitaire", "sid": "sol_1", "room_id": "hike@chatroom", "title": "周日北高峰清晨看日出报名接龙", "content": "1. 林知夏（带急救包）\n2. 陈一舟（带热姜茶）\n3. 王可（带备用头灯）\n4. 周屿", "active_ts": base_day1 + 500},
        {"kind": "solitaire", "sid": "sol_2", "room_id": "design@chatroom", "title": "周四晚团建餐厅投票接龙", "content": "1. 杭帮菜馆（陈一舟、林知夏）\n2. 潮汕牛肉火锅（我）", "active_ts": 1796000000},
    ])

    jsonl = "\n".join(json.dumps(r, ensure_ascii=False) for r in records) + "\n"
    subprocess.run([bin_path, "--root", root, "ingest"], input=jsonl.encode("utf-8"), check=True)

    conn = sqlite3.connect(os.path.join(root, "archive.db"))
    conn.execute(
        "UPDATE blobs SET ocr_text = '北高峰海拔 313.7m 路线指引牌 · 灵隐寺 2.4km · 韬光寺 1.1km' WHERE sha256 = ?",
        (imgs[0][0],),
    )
    conn.execute(
        "UPDATE blobs SET ocr_text = '电子发票 金额合计 ¥248.50 · 杭州山野户外装备有限公司 · 报销凭证' WHERE sha256 = ?",
        (imgs[2][0],),
    )
    segs1 = [
        {"start_ms": 0, "end_ms": 2500, "text": "大家周日早上六点四十准时在灵隐公交站集合"},
        {"start_ms": 2500, "end_ms": 5100, "text": "韬光古道台阶早上可能有露水，一定穿防滑鞋"},
        {"start_ms": 5100, "end_ms": 7500, "text": "到北高峰山顶大概七点半，刚好能看日出云海"},
    ]
    segs2 = [
        {"start_ms": 0, "end_ms": 2600, "text": "我把北高峰原图和轨迹都整理好了"},
        {"start_ms": 2600, "end_ms": 5000, "text": "周末出发前再看一眼天气预报就行"},
    ]
    conn.execute(
        "UPDATE blobs SET transcript_text = ?, transcript_segments_json = ?, enrich_model = 'whisper-large-v3' WHERE sha256 = ?",
        (" ".join(s["text"] for s in segs1), json.dumps(segs1, ensure_ascii=False), wav1[0]),
    )
    conn.execute(
        "UPDATE blobs SET transcript_text = ?, transcript_segments_json = ?, enrich_model = 'whisper-large-v3' WHERE sha256 = ?",
        (" ".join(s["text"] for s in segs2), json.dumps(segs2, ensure_ascii=False), wav2[0]),
    )
    conn.execute(
        "UPDATE messages SET note = 'AA 门票与大巴已结清', tags_json = ? WHERE msg_key = 'srv:hike@chatroom:120'",
        (json.dumps(["徒步", "财务", "2026"], ensure_ascii=False),),
    )
    conn.execute(
        "UPDATE messages SET note = '差旅装备发票归档', tags_json = ? WHERE msg_key = 'srv:design@chatroom:302'",
        (json.dumps(["报销", "财务"], ensure_ascii=False),),
    )
    conn.execute(
        "UPDATE articles SET note = '杭州最经典新手进阶线', tags_json = ? WHERE canonical_key = 'mp:demo:trail-1'",
        (json.dumps(["徒步", "攻略"], ensure_ascii=False),),
    )
    now_ms = 1797370000000
    for name, q, flt, seen, offs in [
        ("报销发票凭证", "发票", {"kind": "ocr"}, 1794000000, 0),
        ("北高峰徒步讨论", "北高峰", {"room": "hike@chatroom"}, 1797100000, 1000),
        ("妈妈的语音叮嘱", "", {"sender": "wxid_mom", "kind": "voice"}, 1796000000, 2000),
    ]:
        conn.execute(
            "INSERT INTO saved_searches(name, q, filters_json, last_seen_ts, created_ms, updated_ms) VALUES(?, ?, ?, ?, ?, ?)",
            (name, q, json.dumps(flt, ensure_ascii=False), seen, now_ms - offs, now_ms - offs),
        )
    conn.commit()
    conn.close()

    csv_nov = os.path.join(root, "wechat-2026-11.csv")
    with open(csv_nov, "w", encoding="utf-8-sig") as f:
        f.write("微信支付账单明细,,,,,,,,\n")
        f.write("交易时间,交易类型,交易对方,商品,收/支,金额(元),支付方式,当前状态,交易单号,商户单号,备注\n")
        f.write("2026-11-28 19:20:00,商户消费,山野户外旗舰店,防风软壳冲锋衣,支出,¥680.00,零钱,支付成功,4200001001,M1001,/\n")
        f.write("2026-11-26 12:15:00,商户消费,知味观,片儿川与小笼包,支出,¥46.50,零钱,支付成功,4200001002,M1002,/\n")
        f.write("2026-11-22 18:05:00,转账,陈一舟,摄影棚分摊,收入,¥320.00,零钱,已收钱,4200001003,M1003,/\n")
        f.write("2026-11-18 09:40:00,商户消费,杭州地铁,地铁出行,支出,¥8.00,零钱,支付成功,4200001004,M1004,/\n")

    csv_dec = os.path.join(root, "wechat-2026-12.csv")
    with open(csv_dec, "w", encoding="utf-8-sig") as f:
        f.write("微信支付账单明细,,,,,,,,\n")
        f.write("交易时间,交易类型,交易对方,商品,收/支,金额(元),支付方式,当前状态,交易单号,商户单号,备注\n")
        f.write("2026-12-15 07:15:00,商户消费,灵隐山野咖啡,手冲美式与牛角包,支出,¥58.00,零钱,支付成功,4200002001,M2001,/\n")
        f.write("2026-12-15 11:20:00,转账,林知夏,门票与大巴 AA,收入,¥86.00,零钱,已收钱,4200002002,M2002,/\n")
        f.write("2026-12-12 20:10:00,商户消费,山姆会员店,徒步能量棒与饮用水,支出,¥184.50,零钱,支付成功,4200002003,M2003,/\n")
        f.write("2026-12-10 15:30:00,商户消费,老和山书店,江南古道图志,支出,¥79.00,零钱,支付成功,4200002004,M2004,/\n")
        f.write("2026-12-08 14:12:00,商户退款,山野户外旗舰店,退回多买的手套,收入,¥65.00,零钱,已全额退款,4200002005,M1001,/\n")
        f.write("2026-12-03 18:45:00,商户消费,浙大玉泉拌川馆,徒步聚餐,支出,¥248.50,零钱,支付成功,4200002006,M2006,/\n")

    subprocess.run([bin_path, "--root", root, "import-csv", csv_nov], check=True)
    subprocess.run([bin_path, "--root", root, "import-csv", csv_dec], check=True)
    os.remove(csv_nov)
    os.remove(csv_dec)

    subprocess.run([bin_path, "--root", root, "rebuild"], check=True)
    print(f"Demo archive seeded at {root}", file=sys.stderr)


def main() -> None:
    parser = argparse.ArgumentParser(description="Seed a demo wx-db archive for UI styling & QA.")
    parser.add_argument("--root", default="/tmp/wx-db-demo-archive", help="Target demo archive directory")
    parser.add_argument("--bin", default="target/debug/wx-db", help="Path to compiled wx-db binary")
    args = parser.parse_args()
    seed(args.root, args.bin)


if __name__ == "__main__":
    main()
