"""계정별 일정 저장과 월 단위 보존 범위 관리. 모델과 독립적으로 실행된다."""
from __future__ import annotations

from contextlib import contextmanager
from datetime import date, datetime, timedelta
from pathlib import Path
import sqlite3
from typing import Callable
from uuid import uuid4, uuid5, NAMESPACE_URL


def month_shift(day: date, months: int) -> date:
    year, month = divmod(day.year * 12 + day.month - 1 + months, 12)
    return date(year, month + 1, 1)


def timestamp(value: str) -> datetime:
    parsed = datetime.fromisoformat(value)
    if parsed.utcoffset() is None:
        raise ValueError("날짜와 시간에는 UTC 오프셋이 필요합니다.")
    return parsed


def event_values(title: str, start: str, end: str, notes: str = "", all_day: bool = False) -> tuple:
    if not title.strip():
        raise ValueError("일정 제목은 비어 있을 수 없습니다.")
    a, b = timestamp(start), timestamp(end)
    if b <= a:
        raise ValueError("종료 시각은 시작 시각보다 늦어야 합니다.")
    if all_day and (a.time() != datetime.min.time() or b.time() != datetime.min.time()):
        raise ValueError("종일 일정은 시작일과 종료일 자정으로 지정해야 합니다. 종료일은 제외됩니다.")
    return title, a.isoformat(), b.isoformat(), notes, int(all_day), a.timestamp(), b.timestamp(), a.date().isoformat(), b.date().isoformat()


class CalendarService:
    """메인 일정 24개월, 미래 예약 및 반복 규칙은 별도로 보존한다."""

    def __init__(self, path: str | Path, *, today: Callable[[], date] = date.today):
        self.path = Path(path)
        self.today = today

    def window(self) -> tuple[date, date]:
        today = self.today()
        return month_shift(today, -11), month_shift(today, 13)

    @contextmanager
    def _db(self):
        self.path.parent.mkdir(parents=True, exist_ok=True)
        db = sqlite3.connect(self.path, timeout=15)
        db.row_factory = sqlite3.Row
        try:
            db.execute("PRAGMA foreign_keys=ON")
            db.executescript("""
                CREATE TABLE IF NOT EXISTS calendar_events (
                    owner TEXT NOT NULL, id TEXT NOT NULL, title TEXT NOT NULL,
                    start TEXT NOT NULL, end TEXT NOT NULL, notes TEXT NOT NULL,
                    all_day INTEGER NOT NULL, start_ts REAL NOT NULL, end_ts REAL NOT NULL,
                    start_day TEXT NOT NULL, end_day TEXT NOT NULL, rule_id TEXT,
                    PRIMARY KEY(owner,id)
                );
                CREATE TABLE IF NOT EXISTS calendar_future (
                    owner TEXT NOT NULL, id TEXT NOT NULL, title TEXT NOT NULL,
                    start TEXT NOT NULL, end TEXT NOT NULL, notes TEXT NOT NULL,
                    all_day INTEGER NOT NULL, start_ts REAL NOT NULL, end_ts REAL NOT NULL,
                    start_day TEXT NOT NULL, end_day TEXT NOT NULL, rule_id TEXT,
                    PRIMARY KEY(owner,id)
                );
                CREATE TABLE IF NOT EXISTS calendar_rules (
                    owner TEXT NOT NULL, id TEXT NOT NULL, title TEXT NOT NULL,
                    start TEXT NOT NULL, end TEXT NOT NULL, notes TEXT NOT NULL,
                    all_day INTEGER NOT NULL, frequency TEXT NOT NULL,
                    interval INTEGER NOT NULL, until_date TEXT,
                    PRIMARY KEY(owner,id)
                );
                CREATE TABLE IF NOT EXISTS calendar_window (
                    owner TEXT PRIMARY KEY, lower_day TEXT NOT NULL, upper_day TEXT NOT NULL
                );
                CREATE INDEX IF NOT EXISTS calendar_events_range
                    ON calendar_events(owner,start_ts,end_ts);
                CREATE INDEX IF NOT EXISTS calendar_future_date
                    ON calendar_future(owner,start_day);
            """)
            db.execute("BEGIN IMMEDIATE")
            yield db
            db.commit()
        except BaseException:
            db.rollback()
            raise
        finally:
            db.close()

    @staticmethod
    def _event(row):
        return {key: (bool(row[key]) if key == "all_day" else row[key])
                for key in ("id", "title", "start", "end", "notes", "all_day", "rule_id")}

    @staticmethod
    def _rule(row):
        return {key: (bool(row[key]) if key == "all_day" else row[key])
                for key in ("id", "title", "start", "end", "notes", "all_day",
                            "frequency", "interval", "until_date")}

    @staticmethod
    def _insert(db, table, owner, event_id, values, rule_id=None):
        # table은 외부 인자가 아닌 내부 저장소 선택 결과다.
        db.execute(f"INSERT INTO {table} VALUES (?,?,?,?,?,?,?,?,?,?,?,?)",
                   (owner, event_id, *values, rule_id))

    @staticmethod
    def _matches(day: date, origin: date, frequency: str, interval: int) -> bool:
        days = (day - origin).days
        if days < 0:
            return False
        if frequency == "daily":
            return days % interval == 0
        if frequency == "weekly":
            return days % (7 * interval) == 0
        if frequency == "monthly":
            months = (day.year - origin.year) * 12 + day.month - origin.month
            return months % interval == 0 and day.day == origin.day
        if frequency == "yearly":
            return (day.year - origin.year) % interval == 0 and (day.month, day.day) == (origin.month, origin.day)
        raise ValueError("지원하지 않는 반복 주기입니다.")

    def _materialize(self, db, owner, rule, lower, upper):
        anchor = timestamp(rule["start"])
        duration = timestamp(rule["end"]) - anchor
        until = date.fromisoformat(rule["until_date"]) if rule["until_date"] else None
        day = max(lower, anchor.date())
        while day < upper and (until is None or day <= until):
            if self._matches(day, anchor.date(), rule["frequency"], rule["interval"]):
                start = anchor + timedelta(days=(day - anchor.date()).days)
                event_id = str(uuid5(NAMESPACE_URL, f'{rule["id"]}/{day.isoformat()}'))
                values = event_values(rule["title"], start.isoformat(), (start + duration).isoformat(),
                                      rule["notes"], bool(rule["all_day"]))
                exists = db.execute("SELECT 1 FROM calendar_events WHERE owner=? AND id=?",
                                    (owner, event_id)).fetchone()
                if exists is None:
                    self._insert(db, "calendar_events", owner, event_id, values, rule["id"])
            day += timedelta(days=1)

    def _refresh(self, db, owner):
        lower, upper = self.window()
        lo, hi = lower.isoformat(), upper.isoformat()
        prior = db.execute("SELECT lower_day,upper_day FROM calendar_window WHERE owner=?", (owner,)).fetchone()
        if prior is not None and tuple(prior) == (lo, hi):
            return lower, upper
        db.execute("DELETE FROM calendar_events WHERE owner=? AND start_day<?", (owner, lo))
        # 시계가 뒤로 이동하면 범위를 벗어난 일회 일정은 예약으로 복귀시킨다.
        db.execute("""INSERT INTO calendar_future SELECT * FROM calendar_events
                      WHERE owner=? AND start_day>=? AND rule_id IS NULL""", (owner, hi))
        db.execute("DELETE FROM calendar_events WHERE owner=? AND start_day>=?", (owner, hi))
        # 장기간 서버가 꺼져 있었더라도 이미 보존 기한이 지난 예약은 제거한다.
        db.execute("DELETE FROM calendar_future WHERE owner=? AND start_day<?", (owner, lo))
        db.execute("""INSERT INTO calendar_events SELECT * FROM calendar_future
                      WHERE owner=? AND start_day>=? AND start_day<?""", (owner, lo, hi))
        db.execute("DELETE FROM calendar_future WHERE owner=? AND start_day<?", (owner, hi))
        for rule in db.execute("SELECT * FROM calendar_rules WHERE owner=?", (owner,)).fetchall():
            self._materialize(db, owner, rule, lower, upper)
        db.execute("""INSERT INTO calendar_window VALUES (?,?,?)
                      ON CONFLICT(owner) DO UPDATE SET lower_day=excluded.lower_day, upper_day=excluded.upper_day""",
                   (owner, lo, hi))
        return lower, upper

    def refresh(self, owner):
        with self._db() as db:
            lower, upper = self._refresh(db, owner)
            return {"start_date": lower.isoformat(), "end_date_exclusive": upper.isoformat()}

    def _target(self, values, lower, upper):
        start_day = date.fromisoformat(values[7])
        if start_day < lower:
            raise ValueError("이미 보존 범위를 벗어난 과거 일정은 등록할 수 없습니다.")
        return "calendar_future" if start_day >= upper else "calendar_events"

    def create(self, owner, title, start, end, notes="", all_day=False):
        values = event_values(title, start, end, notes, all_day)
        with self._db() as db:
            lower, upper = self._refresh(db, owner)
            table = self._target(values, lower, upper)
            event_id = str(uuid4())
            self._insert(db, table, owner, event_id, values)
            return self._read(db, owner, event_id)

    @staticmethod
    def _find(db, owner, event_id):
        for table in ("calendar_events", "calendar_future"):
            row = db.execute(f"SELECT * FROM {table} WHERE owner=? AND id=?", (owner, event_id)).fetchone()
            if row is not None:
                return table, row
        raise KeyError("해당 일정 ID가 존재하지 않습니다.")

    def _read(self, db, owner, event_id):
        table, row = self._find(db, owner, event_id)
        return {**self._event(row), "future_reservation": table == "calendar_future"}

    def get(self, owner, event_id):
        with self._db() as db:
            self._refresh(db, owner)
            return self._read(db, owner, event_id)

    def update(self, owner, event_id, title=None, start=None, end=None, notes=None, all_day=None):
        with self._db() as db:
            lower, upper = self._refresh(db, owner)
            table, row = self._find(db, owner, event_id)
            if row["rule_id"] is not None:
                raise ValueError("반복 일정의 개별 발생은 수정할 수 없습니다. 반복 규칙을 관리하세요.")
            fields = (title, start, end, notes, all_day)
            values = event_values(*(row[key] if value is None else value for key, value in
                                    zip(("title", "start", "end", "notes", "all_day"), fields)))
            target = self._target(values, lower, upper)
            db.execute(f"DELETE FROM {table} WHERE owner=? AND id=?", (owner, event_id))
            self._insert(db, target, owner, event_id, values)
            return self._read(db, owner, event_id)

    def delete(self, owner, event_id):
        with self._db() as db:
            self._refresh(db, owner)
            table, row = self._find(db, owner, event_id)
            if row["rule_id"] is not None:
                raise ValueError("반복 일정의 개별 발생은 삭제할 수 없습니다. 반복 규칙을 관리하세요.")
            db.execute(f"DELETE FROM {table} WHERE owner=? AND id=?", (owner, event_id))
            return {"deleted_id": event_id}

    def list(self, owner, start, end, limit=50, offset=0):
        a, b = timestamp(start), timestamp(end)
        if b <= a:
            raise ValueError("조회 종료 시각은 시작 시각보다 늦어야 합니다.")
        with self._db() as db:
            lo, hi = self._refresh(db, owner)
            if a.date() < lo or b.date() > hi or (b.date() == hi and b.time() != datetime.min.time()):
                raise ValueError(f"조회 범위는 {lo}부터 {hi} (종료 미포함)까지입니다. 미래 예약은 별도 조회하세요.")
            rows = db.execute("""SELECT * FROM calendar_events WHERE owner=? AND start_ts<? AND end_ts>?
                                 ORDER BY start_ts,id LIMIT ? OFFSET ?""",
                              (owner, b.timestamp(), a.timestamp(), limit + 1, offset)).fetchall()
            return {"events": [self._event(r) for r in rows[:limit]],
                    "next_offset": offset + limit if len(rows) > limit else None,
                    "window_start": lo.isoformat(), "window_end_exclusive": hi.isoformat()}

    def free_time(self, owner, start, end, minimum_minutes=1):
        a, b = timestamp(start), timestamp(end)
        if b <= a or minimum_minutes < 1:
            raise ValueError("빈 시간 조회 범위 또는 최소 분이 올바르지 않습니다.")
        with self._db() as db:
            lo, hi = self._refresh(db, owner)
            if a.date() < lo or b.date() > hi or (b.date() == hi and b.time() != datetime.min.time()):
                raise ValueError(f"조회 범위는 {lo}부터 {hi} (종료 미포함)까지입니다.")
            rows = db.execute(
                "SELECT start_ts,end_ts FROM calendar_events WHERE owner=? AND start_ts<? AND end_ts>? ORDER BY start_ts,end_ts",
                (owner, b.timestamp(), a.timestamp()),
            ).fetchall()
            cursor, end_ts = a.timestamp(), b.timestamp()
            gaps = []

            def append_gap(left, right):
                if right - left >= minimum_minutes * 60:
                    gaps.append({"start": datetime.fromtimestamp(left, a.tzinfo).isoformat(),
                                 "end": datetime.fromtimestamp(right, a.tzinfo).isoformat(),
                                 "minutes": (right-left)/60})

            for row in rows:
                append_gap(cursor, min(row["start_ts"], end_ts))
                cursor = max(cursor, row["end_ts"])
            append_gap(cursor, end_ts)
            return {"free_intervals": gaps}

    def list_future(self, owner, limit=50, offset=0):
        with self._db() as db:
            self._refresh(db, owner)
            rows = db.execute("SELECT * FROM calendar_future WHERE owner=? ORDER BY start_ts,id LIMIT ? OFFSET ?",
                              (owner, limit + 1, offset)).fetchall()
            return {"events": [self._event(r) for r in rows[:limit]],
                    "next_offset": offset + limit if len(rows) > limit else None}

    def create_rule(self, owner, title, start, end, frequency, interval=1, until_date=None, notes="", all_day=False):
        values = event_values(title, start, end, notes, all_day)
        if frequency not in ("daily", "weekly", "monthly", "yearly") or interval < 1:
            raise ValueError("반복 주기 또는 간격이 올바르지 않습니다.")
        if until_date is not None and date.fromisoformat(until_date) < date.fromisoformat(values[7]):
            raise ValueError("반복 종료일은 최초 시작일 이상이어야 합니다.")
        with self._db() as db:
            lo, hi = self._refresh(db, owner)
            rule_id = str(uuid4())
            db.execute("INSERT INTO calendar_rules VALUES (?,?,?,?,?,?,?,?,?,?)",
                       (owner, rule_id, *values[:5], frequency, interval, until_date))
            rule = db.execute("SELECT * FROM calendar_rules WHERE owner=? AND id=?", (owner, rule_id)).fetchone()
            self._materialize(db, owner, rule, lo, hi)
            return self._rule(rule)

    def list_rules(self, owner, limit=50, offset=0):
        with self._db() as db:
            self._refresh(db, owner)
            rows = db.execute("SELECT * FROM calendar_rules WHERE owner=? ORDER BY id LIMIT ? OFFSET ?",
                              (owner, limit + 1, offset)).fetchall()
            return {"rules": [self._rule(r) for r in rows[:limit]],
                    "next_offset": offset + limit if len(rows) > limit else None}

    def delete_rule(self, owner, rule_id):
        with self._db() as db:
            self._refresh(db, owner)
            result = db.execute("DELETE FROM calendar_rules WHERE owner=? AND id=?", (owner, rule_id))
            if result.rowcount != 1:
                raise KeyError("반복 규칙 ID가 존재하지 않습니다.")
            # 이미 지나간 발생 기록은 보존하고 오늘 이후의 발생만 제거한다.
            db.execute("DELETE FROM calendar_events WHERE owner=? AND rule_id=? AND start_day>=?",
                       (owner, rule_id, self.today().isoformat()))
            return {"deleted_rule_id": rule_id}
