#!/usr/bin/env python3
"""Write seed corpora for the fuzz targets.

    python3 fuzz/seeds.py <out-dir>      (run from the repository root)

Writes <out-dir>/<target>/*. FIT seeds are built here from message
definitions, so that there are small ones covering developer fields,
compressed timestamps, and every base type (the fixtures are 20-80KB).
"""
import gzip, io, json, os, struct, sys, zipfile

out = sys.argv[1]
FIX = "tests/fixtures"

def put(target, name, data):
    d = os.path.join(out, target)
    os.makedirs(d, exist_ok=True)
    if isinstance(data, str):
        data = data.encode()
    with open(os.path.join(d, name), "wb") as f:
        f.write(data)

def fixture(path):
    with open(os.path.join(FIX, path), "rb") as f:
        return f.read()

# ---- FIT -----------------------------------------------------------------
ENUM, SINT8, UINT8, SINT16, UINT16, SINT32, UINT32, STRING = 0x00, 0x01, 0x02, 0x83, 0x84, 0x85, 0x86, 0x07
FLOAT32, FLOAT64, UINT8Z, UINT16Z, UINT32Z, BYTE, SINT64, UINT64, UINT64Z = 0x88, 0x89, 0x0A, 0x8B, 0x8C, 0x0D, 0x8E, 0x8F, 0x90

def definition(local, mesg, fields, dev=(), big=False):
    hdr = 0x40 | local | (0x20 if dev else 0)
    b = bytes([hdr, 0, 1 if big else 0]) + struct.pack(">H" if big else "<H", mesg) + bytes([len(fields)])
    for num, size, base in fields:
        b += bytes([num, size, base])
    if dev:
        b += bytes([len(dev)])
        for num, size, idx in dev:
            b += bytes([num, size, idx])
    return b

def data(local, payload):
    return bytes([local]) + payload

def compressed(local, offset, payload):
    return bytes([0x80 | (local << 5) | (offset & 0x1F)]) + payload

def semi(deg):
    return max(-2**31, min(2**31 - 1, int(deg * (2**31) / 180)))

T0 = 1100000000  # FIT epoch seconds

FILE_ID = definition(0, 0, [(0, 1, ENUM), (1, 2, UINT16), (4, 4, UINT32)]) + data(0, struct.pack("<BHI", 4, 1, T0))
SESSION_DEF = definition(1, 18, [(253, 4, UINT32), (2, 4, UINT32), (5, 1, ENUM), (6, 1, ENUM), (9, 4, UINT32)])
def session(sport=2, sub=0):
    return SESSION_DEF + data(1, struct.pack("<IIBBI", T0 + 60, T0, sport, sub, 12345))
RECORD_DEF = definition(2, 20, [(253, 4, UINT32), (0, 4, SINT32), (1, 4, SINT32), (2, 2, UINT16), (78, 4, UINT32)])
def record(i, lat=52.5, lng=13.4):
    return data(2, struct.pack("<IiiHI", T0 + i, semi(lat + i * 1e-4), semi(lng + i * 2e-4), 2500 + i, 2500 + i))

def body_basic(n=8, **kw):
    return FILE_ID + RECORD_DEF + b"".join(record(i) for i in range(n)) + session(**kw)

def body_compressed():
    d = definition(3, 20, [(0, 4, SINT32), (1, 4, SINT32)])
    b = FILE_ID + RECORD_DEF + record(0) + d
    for i in range(1, 40):
        b += compressed(3, i * 7, struct.pack("<ii", semi(52.5 + i * 1e-4), semi(13.4)))
    return b + session()

def body_developer():
    dev_id = definition(4, 207, [(1, 16, BYTE), (3, 1, UINT8)]) + data(4, bytes(range(16)) + b"\0")
    desc_def = definition(5, 206, [(0, 1, UINT8), (1, 1, UINT8), (2, 1, UINT8), (3, 8, STRING), (8, 4, STRING), (14, 1, UINT8)])
    desc = data(5, bytes([0, 0, FLOAT32]) + b"doughnut" + b"cnt\0" + bytes([255]))
    desc2 = data(5, bytes([0, 1, STRING]) + b"note\0\0\0\0" + b"\0\0\0\0" + bytes([2]))
    rec_def = definition(6, 20, [(253, 4, UINT32), (0, 4, SINT32), (1, 4, SINT32)], dev=[(0, 4, 0), (1, 6, 0)])
    b = FILE_ID + dev_id + desc_def + desc + desc2 + rec_def
    for i in range(6):
        b += data(6, struct.pack("<Iiif", T0 + i, semi(-33.9 + i * 1e-4), semi(151.2), 1.5 * i) + b"hello\0")
    return b + session()

def body_types():
    fields = [(253, 4, UINT32), (0, 4, SINT32), (1, 4, SINT32), (3, 1, UINT8), (4, 1, UINT8), (5, 4, UINT32),
              (6, 2, UINT16), (7, 2, UINT16), (13, 1, SINT8), (30, 1, UINT8), (39, 2, UINT16), (40, 2, UINT16),
              (41, 2, UINT16), (73, 4, UINT32), (78, 4, UINT32), (200, 8, FLOAT64), (201, 8, SINT64),
              (202, 8, UINT64), (203, 8, UINT64Z), (204, 4, UINT32Z), (205, 2, UINT16Z), (206, 1, UINT8Z),
              (207, 6, BYTE), (208, 5, STRING), (209, 4, FLOAT32)]
    d = definition(7, 20, fields)
    b = FILE_ID + d
    for i in range(4):
        b += data(7, struct.pack("<IiiBBIHHbBHHHIIdqQQIHB", T0 + i, semi(1 + i * 1e-3), semi(179.9995 + i * 1e-3 - (360 if i > 1 else 0)),
                                 140, 80, 1000 * i, 2000, 150, 20, 1, 1, 2, 3, 5000, 3000, 1.5, -5, 5, 0, 7, 8, 9)
                  + b"\1\2\3\4\5\6" + b"abc\0\0" + struct.pack("<f", 2.5))
    # Big-endian definition, and an array field
    be = definition(8, 20, [(253, 4, UINT32), (0, 4, SINT32), (1, 4, SINT32), (108, 8, UINT16)], big=True)
    b += be + data(8, struct.pack(">Iii4H", T0 + 9, semi(1.01), semi(-179.99), 1, 2, 3, 4))
    return b + session(sport=1, sub=1)

def body_edge():
    b = FILE_ID + RECORD_DEF
    pts = [(89.9999, 0), (-89.9999, 0), (0, 180), (0, -180), (90, 180), (0, 0), (0, 0), (85.06, 10), (-85.06, 10)]
    for i, (lat, lng) in enumerate(pts):
        b += data(2, struct.pack("<IiiHI", (T0 + i * 100000) & 0xFFFFFFFF, max(-2**31, min(2**31 - 1, semi(lat))),
                                 max(-2**31, min(2**31 - 1, semi(lng))), 0xFFFF, 0xFFFFFFFF))
    b += data(2, struct.pack("<IiiHI", 0xFFFFFFFF, 0x7FFFFFFF, 0x7FFFFFFF, 0, 0))
    b += data(2, struct.pack("<IiiHI", 0, -2**31, -2**31, 0, 0))
    return b + session(sport=2, sub=58)  # virtual_activity

bodies = {
    "basic": body_basic(), "one": body_basic(1), "long": body_basic(200), "compressed": body_compressed(),
    "developer": body_developer(), "types": body_types(), "edge": body_edge(),
    "virtual": body_basic(sub=58), "indoor": body_basic(sub=6),
}
for name, body in bodies.items():
    put("fit", "wrap-" + name, b"\x01" + body)
    put("fit", "chain-" + name, b"\x02" + body + body_basic(3))
    put("fit", "gz-" + name, b"\x03" + body)
    put("fit", "keep-" + name, b"\x81" + body)
for fx in ["activities/sample.fit", "activities/virtual/virtual-ride.fit"]:
    raw = fixture(fx)
    name = os.path.basename(fx)
    put("fit", "raw-" + name, b"\x00" + raw)
    put("fit", "rawgz-" + name, b"\x04" + gzip.compress(raw))
    inner = raw[raw[0]:-2]
    put("fit", "wrap-" + name, b"\x01" + inner)
    put("fit", "wrap4k-" + name, b"\x01" + inner[:4096])

# ---- GPX / TCX -------------------------------------------------------------
GPX_EXTRA = {
    "min": '<gpx><trk><trkseg><trkpt lat="1" lon="2"/><trkpt lat="1.001" lon="2.001"/></trkseg></trk></gpx>',
    "full": '<?xml version="1.0" encoding="UTF-8"?><gpx version="1.1" creator="x" xmlns="http://www.topografix.com/GPX/1/1" xmlns:gpxtpx="http://www.garmin.com/xmlschemas/TrackPointExtension/v1">'
            '<metadata><name>m</name><time>2024-01-02T03:04:05Z</time><link href="h"><text>t</text></link></metadata>'
            '<wpt lat="1" lon="2"><name>w</name></wpt><rte><rtept lat="1" lon="2"/></rte>'
            '<trk><name>A &amp; B &#65; <![CDATA[c<d]]></name><desc>d</desc><cmt>c</cmt><src>s</src><type>VirtualRide</type><link href="x"><text>y</text><type>z</type></link>'
            '<extensions><gpxtpx:TrackExtension><name>n</name></gpxtpx:TrackExtension></extensions>'
            '<trkseg><trkpt lat="52.5" lon="13.4"><ele>34.5</ele><time>2024-01-02T03:04:05.123+01:00</time><extensions><gpxtpx:TrackPointExtension><gpxtpx:hr>120</gpxtpx:hr></gpxtpx:TrackPointExtension></extensions></trkpt>'
            '<trkpt lon="13.41" lat=" 52.51 "><ele>-1e2</ele><time>2024-01-02T03:05:05Z</time></trkpt><!-- c --><trkpt lat="52.52" lon="13.42"/></trkseg>'
            '<trkseg><trkpt lat="-33.9" lon="180"/><trkpt lat="-33.9" lon="-180"/><trkpt lat="NaN" lon="inf"/></trkseg></trk>'
            '<trk><name>two</name><trkseg><trkpt lat="89.99999" lon="0"/><trkpt lat="90" lon="1e-320"/><trkpt lat="1e400" lon="0"/></trkseg></trk><trk/></gpx>',
    "doctype": '<!DOCTYPE gpx [<!ENTITY a "aaaa"><!ENTITY b "&a;&a;">]><gpx><trk><name>&b;&lt;&unknown;</name><trkseg><trkpt lat="1" lon="2"/><trkpt lat="1.1" lon="2"/></trkseg></trk></gpx>',
}
gpx = {os.path.basename(p): fixture(p) for p in ["activities/sample.gpx", "activities/corrupted.gpx", "activities/virtual/virtual_ride.gpx"]}
with open("tests/fixtures_multitrack/multi_track.gpx", "rb") as f:
    gpx["multi"] = f.read()
gpx.update({k: v.encode() for k, v in GPX_EXTRA.items()})
gpx["utf16"] = '<?xml version="1.0" encoding="UTF-16"?>'.encode("utf-16") + GPX_EXTRA["min"].encode("utf-16-le")
gpx["bom"] = b"\xef\xbb\xbf" + GPX_EXTRA["min"].encode()
for name, body in gpx.items():
    put("gpx", "plain-" + name, b"\x00" + body)
    put("gpx", "gz-" + name, b"\x01" + gzip.compress(body))
    put("gpx", "both-" + name, b"\x02" + body)
    put("gpx", "keep-" + name, b"\x80" + body)

TCX_EXTRA = {
    "min": '<TrainingCenterDatabase><Activities><Activity Sport="Running"><Id>2024-01-02T03:04:05Z</Id><Lap StartTime="2024-01-02T03:04:05Z"><Track>'
           '<Trackpoint><Time>2024-01-02T03:04:05Z</Time><Position><LatitudeDegrees>1</LatitudeDegrees><LongitudeDegrees>2</LongitudeDegrees></Position><AltitudeMeters>5</AltitudeMeters></Trackpoint>'
           '<Trackpoint><Time>2024-01-02T03:04:06.5+02:00</Time><Position><LongitudeDegrees>2.001</LongitudeDegrees><LatitudeDegrees>1.001</LatitudeDegrees></Position></Trackpoint>'
           '<Trackpoint><Position><LatitudeDegrees> 1e0 </LatitudeDegrees></Position></Trackpoint>'
           '</Track><Track/></Lap><Lap><Track><Trackpoint><Position><LatitudeDegrees>NaN</LatitudeDegrees><LongitudeDegrees>&#49;<![CDATA[2]]></LongitudeDegrees></Position></Trackpoint></Track></Lap>'
           '<Notes>n &amp; m</Notes><Creator><Name>dev</Name></Creator></Activity><Activity Sport="Other"/></Activities><Courses><Course><Name>c</Name></Course></Courses></TrainingCenterDatabase>',
}
tcx = {os.path.basename(p): fixture(p) for p in ["activities/sample.tcx", "activities/no_track_data.tcx"]}
tcx.update({k: v.encode() for k, v in TCX_EXTRA.items()})
tcx["leading-space"] = b"   \n" + TCX_EXTRA["min"].encode()
for name, body in tcx.items():
    put("tcx", "plain-" + name, b"\x00" + body)
    put("tcx", "gz-" + name, b"\x01" + gzip.compress(body))
    put("tcx", "both-" + name, b"\x02" + body)

# ---- filter / http / misc ---------------------------------------------------
filters = [
    'activity_type = ride', 'total_distance >= 12.5 && commute = true', '!(n < 3) || has? "a b"',
    'activity_type in [ride, "run", 3, true]', "'a.b' like 'dot%'", 'n != -1.5', '((a = 1))', 'has? é',
    '"quote\'d" = x', "'a[0]' <= 1 && (s > '0' || !(null = false))", 'like like "%"', 'in in [in]', 'big > 1e300',
]
for i, f in enumerate(filters):
    put("filter", f"f{i}", f)

urls = [
    (1, "10/550/335"), (1, "10/550/335@2x?color=blue-red"), (1, "2/2/1@small?gradient=0:001122;25:789;50:334455;75:ffffff33"),
    (2, "?filter=activity_type%20=%20ride&before=2024-01-01&after=2020-12-31"), (2, "@2x?filter=has?%20commute"),
    (3, "filter=n%3E1&before=2030-01-01"), (4, "key=activity_type&filter=commute=true"), (4, "key=total_distance"),
    (5, "width=200&height=100&color=pinkish"), (6, "bounds=-180,-85,180,85"), (6, "bounds=13.39,52.49,13.45,52.53&gradient=1:f00;255:fff"),
    (7, "lng=13.41&lat=52.5&radius=20&zoom=14"), (7, "lng=13.4&lat=52.5&radius=1&zoom=22&filter=commute=true"),
    (0, "/"), (0, "/static/app.js"), (0, "/api/activity-count"),
]
for i, (p, u) in enumerate(urls):
    put("http", f"u{i}", bytes([p]) + u.encode())

misc = [
    (0, "0:001122;25:789;50:334455;75:ffffff33"), (0, "1:FF0000;255:FFFFFF"), (1, "-180,-85,180,85"), (1, "13.3,52.4,13.6,52.6"),
    (1, "179.9,-1,-179.9,1"), (2, "10/550/335"), (2, "0/0/0"), (3, "52.5,13.4"), (3, " -90 , 180 "), (4, "2024-01-02"),
    (5, "2024-01-02T03:04:05Z"), (5, "2024-01-02T03:04:05.123+01:00"), (5, "a &amp; b &#x41;"), (6, "a.GPX.GZ"), (6, "b.fit"),
    (7, "filename,Activity ID,Activity Type,Distance\nactivities/a.gpx,123,Ride,12.5\n"),
    (7, 'Filename,name,commute,json\nactivities/a.gpx,"a ""b""",true,"{""k"":[1]}"\nother.gpx,x,,\n'),
    (7, "name\nx\n"),
]
for i, (p, m) in enumerate(misc):
    put("misc", f"m{i}", bytes([p]) + m.encode())

# ---- sources ---------------------------------------------------------------
strava = {"id": 1, "name": "Ride", "type": "Ride", "map": {"polyline": "_p~iF~ps|U_ulLnnqC_mqNvxq`@"},
          "start_date": "2024-01-02T03:04:05Z", "distance": 1000.5, "average_speed": 5.5, "max_speed": 9.0,
          "total_elevation_gain": 10, "elev_low": 1.5, "elev_high": 20, "gear": {"id": "b1", "name": "bike"},
          "laps": [{"a": 1}], "commute": True, "athlete": {"id": 5}, "kudos_count": 3, "description": None}
put("sources", "strava", b"\x00" + json.dumps(strava).encode())
put("sources", "strava-min", b"\x00" + json.dumps({k: strava[k] for k in ["id", "name", "type", "map", "start_date", "distance", "average_speed", "max_speed"]}).encode())
put("sources", "polyline", b"\x01_p~iF~ps|U_ulLnnqC_mqNvxq`@")
put("sources", "polyline2", b"\x01" + b"_p~iF~ps|U" + b"??_@_@" * 20)

small_fit = b"\x0e\x20\x54\x08" + struct.pack("<I", len(bodies["basic"])) + b".FIT\0\0" + bodies["basic"] + b"\0\0"
z = io.BytesIO()
with zipfile.ZipFile(z, "w", zipfile.ZIP_DEFLATED) as zf:
    zf.writestr("readme.txt", "x")
    zf.writestr("1000000001_ACTIVITY.fit", small_fit)
z2 = io.BytesIO()
with zipfile.ZipFile(z2, "w", zipfile.ZIP_STORED) as zf:
    zf.writestr("a.gpx", GPX_EXTRA["min"])
garmin_list = json.loads(fixture("garmin/activities.json"))[:1]
gl = json.dumps(garmin_list, separators=(",", ":")).encode()
gl_min = json.dumps([{"activityId": 7, "activityName": "n", "beginTimestamp": 1700000000000, "startLatitude": 1.5,
                      "activityType": {"typeKey": "cycling"}, "eventType": {"typeKey": "race"}, "ownerId": 1, "x": [1], "distance": 5.5}]).encode()
for name, lst, arc in [("garmin", gl, z.getvalue()), ("garmin-min", gl_min, z.getvalue()), ("garmin-gpx", gl_min, z2.getvalue())]:
    put("sources", name, b"\x02" + struct.pack("<H", len(lst)) + lst + arc)

refs = json.dumps([{"id": "i1", "source": "GARMIN_CONNECT", "external_id": "7"}, {"id": "i2", "source": "STRAVA", "strava_id": "1"}, {"id": "i3"}]).encode()
meta = json.dumps({"name": "n", "start_date": "2024-01-02T03:04:05Z", "type": "Ride", "trainer": False, "gear": {"id": "g", "name": None},
                   "distance": 5, "source": "GARMIN_CONNECT", "external_id": "7", "icu_training_load": 5.5, "tags": ["a"]}).encode()
put("sources", "intervals", b"\x03" + struct.pack("<H", len(refs)) + refs + struct.pack("<H", len(meta)) + meta + small_fit)

# ---- clip / raster: a few byte strings to start from ------------------------
import random
r = random.Random(1)
for i in range(8):
    put("clip", f"c{i}", bytes(r.randrange(256) for _ in range(40 + i * 60)))
    put("raster", f"r{i}", bytes(r.randrange(256) for _ in range(40 + i * 60)))
put("clip", "walk", bytes([0, 1, 0, 0, 0, 255]) + bytes([200, 0x40, 0x42, 0x0F, 0x1F, 200, 0x80, 0xC3, 0xC9, 0x01]) + bytes([130, 5] * 40) + bytes([60, 3, 3, 200, 68, 9, 9, 0, 3]))
put("raster", "zero", bytes(64))
