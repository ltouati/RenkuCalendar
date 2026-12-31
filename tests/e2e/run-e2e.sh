#!/bin/bash
# Copyright 2026, RenkuOS Contributors.
# SPDX-License-Identifier: MIT
#
# Deep QEMU E2E test suite for RenkuCalendar & RenkuTasks (12 cases) with
# live mock Google Calendar / Apple iCloud / CalDAV / ICS sync server and
# Light EN / Dark FR / Modal live screenshots:
#   1. Binaries, CLI --help, raw-secret argv rejection & SpotLight plugin
#   2. Calendar CLI CRUD, RRULE recurrence, RFC 5545 .ics export & re-import
#   3. Live mock Google Calendar + Apple iCloud + CalDAV VEVENT/VTODO + ICS sync
#   4. Tasks CLI CRUD, subtasks, linked event & completion round-trip
#   5. Headless GPUI software render for BOTH Calendar and Tasks
#   6. Calendar GUI 3-pane Week (Light EN & Dark FR) + Month view screenshots
#   7. Calendar interactive Add Account modal (submit + persistence) & New Event persistence
#   8. Calendar drag-and-drop move & resize ICS persistence
#   9. Calendar Edit Event & Delete Event confirmation warning + ICS persistence
#  10. Calendar global Search jump, Day/Month/Year views, Repeat & Alert persistence
#  11. Tasks GUI 3-pane (Light EN & Dark FR) + interactive quick-add persistence
#  12. Tasks interactive New/Edit Task, Subtasks, Priority, Complete, Add List & Confirm-Delete VTODO persistence

set -euo pipefail

WORK="/boot/system/cache/tmp/calendar_e2e"
rm -rf "$WORK" && mkdir -p "$WORK/data" "$WORK/import" "$WORK/markers"
chmod 0700 "$WORK" "$WORK/data" "$WORK/import" "$WORK/markers"

CAL_SIG="application/x-vnd.RenkuOS-Calendar"
TASKS_SIG="application/x-vnd.RenkuOS-Tasks"

export MOCK_GOOGLE_TOKEN="ya29.mock-renku-token"
export MOCK_ICLOUD_PASS="abcd-efgh-ijkl-mnop"
export RENKU_PASSWORDS_NO_PROMPT=1

wait_marker() {
  local m="$1" timeout="${2:-20}"
  for _ in $(seq 1 "$((timeout * 5))"); do
    [ -s "$m" ] && return 0
    sleep 0.2
  done
  echo "Timed out waiting for marker: $m" >&2
  return 1
}

case_binaries_cli_and_spotlight() {
  test -x /boot/system/apps/Calendar
  test -x /boot/system/apps/Tasks
  test -x /boot/system/bin/renku-calendar
  test -x /boot/system/bin/renku-tasks
  test -x /boot/system/add-ons/RenkuSpotLight/renku-calendar-plugin

  /boot/system/bin/renku-calendar --help >/dev/null
  /boot/system/bin/renku-tasks --help >/dev/null

  # Raw --password argv must be rejected
  ! /boot/system/bin/renku-calendar account-add --provider icloud --name iCloud --password leak >/dev/null 2>&1

  # SpotLight manifest & quick-add task
  /boot/system/add-ons/RenkuSpotLight/renku-calendar-plugin --manifest | grep -q '"renku-calendar-tasks"'
  /boot/system/add-ons/RenkuSpotLight/renku-calendar-plugin --data-dir "$WORK/data" --execute add_task --payload "SpotLight E2E Task" | grep -q '"ok":true'
  /boot/system/add-ons/RenkuSpotLight/renku-calendar-plugin --data-dir "$WORK/data" --query "SpotLight" | grep -q "SpotLight E2E Task"
}

case_calendar_crud_rrule_and_ics() {
  /boot/system/bin/renku-calendar add --data-dir "$WORK/data" \
    --title "Weekly Architecture Sync" --date 2026-12-29 --start 14:00 --end 15:30 \
    --location "Renku Studio" --rrule "FREQ=WEEKLY;BYDAY=TU;COUNT=3"

  LIST_JSON="$(/boot/system/bin/renku-calendar list --data-dir "$WORK/data" --from 2026-12-28 --to 2027-01-20 --json)"
  echo "$LIST_JSON" | grep -q '"Weekly Architecture Sync"'
  echo "$LIST_JSON" | grep -q '"2026-12-29"'
  echo "$LIST_JSON" | grep -q '"2027-01-05"'
  echo "$LIST_JSON" | grep -q '"2027-01-12"'

  /boot/system/bin/renku-calendar export-ics --data-dir "$WORK/data" --file "$WORK/export.ics"
  grep -q "BEGIN:VEVENT" "$WORK/export.ics"
  grep -q "RRULE:FREQ=WEEKLY" "$WORK/export.ics"

  /boot/system/bin/renku-calendar import-ics --data-dir "$WORK/import" --file "$WORK/export.ics"
  /boot/system/bin/renku-calendar list --data-dir "$WORK/import" --from 2026-12-28 --to 2027-01-20 --json | grep -q '"Weekly Architecture Sync"'
}

case_live_mock_google_icloud_caldav_sync() {
  /boot/system/bin/renku-calendar mock-sync-server --port 18443 --duration-secs 45 > /tmp/cal_mock_srv.log 2>&1 &
  SRV_PID=$!
  sleep 0.5

  /boot/system/bin/renku-calendar account-add --data-dir "$WORK/data" \
    --provider google --name "Google Work" --user "alex@gmail.com" \
    --url "http://127.0.0.1:18443" --password-env MOCK_GOOGLE_TOKEN

  /boot/system/bin/renku-calendar icloud-auth --data-dir "$WORK/data" \
    --name "Apple iCloud" --email "alex@icloud.com" \
    --url "http://127.0.0.1:18443/icloud/" --password-env MOCK_ICLOUD_PASS
  # Verify icloud.json persisted with cached calendar_home_set
  grep -q '"calendar_home_set"' "$WORK/data/icloud.json"
  grep -q '/dav/calendars/alex/' "$WORK/data/icloud.json"

  /boot/system/bin/renku-calendar account-add --data-dir "$WORK/data" \
    --provider ics --name "Holidays" --url "http://127.0.0.1:18443/holidays.ics"

  SYNC_JSON="$(/boot/system/bin/renku-calendar sync --data-dir "$WORK/data" --json)"
  echo "$SYNC_JSON" | grep -q '"provider": "google"'
  echo "$SYNC_JSON" | grep -q '"provider": "icloud"'
  echo "$SYNC_JSON" | grep -q '"provider": "ics"'

  # Verify synced Google Calendar event, CalDAV/iCloud VEVENT + VTODO, and ICS Holiday
  EV_JSON="$(/boot/system/bin/renku-calendar list --data-dir "$WORK/data" --from 2026-12-28 --to 2027-01-05 --json)"
  echo "$EV_JSON" | grep -q '"Google Agenda Standup"'
  echo "$EV_JSON" | grep -q '"Release Sync (CalDAV)"'
  echo "$EV_JSON" | grep -q "New Year's Day"

  # Verify unified shared-model edit, move (time + cross-provider Google -> iCloud/CalDAV), and delete
  DAV_CAL_ID="$(echo "$EV_JSON" | grep -B6 -A2 '"Release Sync (CalDAV)"' | sed -n 's/.*"calendar_id": "\([^"]*\)".*/\1/p' | head -n 1)"
  test -n "$DAV_CAL_ID"

  # 1. Edit Google event title + time and verify re-sync persists the change from Google mock API v3
  /boot/system/bin/renku-calendar edit --data-dir "$WORK/data" \
    --uid "gcal-ev-1" --title "Google Standup Edited" --date 2026-12-31 --start 15:00 --end 16:00
  /boot/system/bin/renku-calendar sync --data-dir "$WORK/data" --json > /dev/null
  EV_EDITED="$(/boot/system/bin/renku-calendar list --data-dir "$WORK/data" --from 2026-12-28 --to 2027-01-05 --json)"
  echo "$EV_EDITED" | grep -q '"Google Standup Edited"'
  echo "$EV_EDITED" | grep -q '"15:00"'

  # 2. Move the edited event from Google Calendar -> Apple iCloud/CalDAV and verify re-sync
  /boot/system/bin/renku-calendar move --data-dir "$WORK/data" \
    --uid "gcal-ev-1" --calendar "$DAV_CAL_ID"
  /boot/system/bin/renku-calendar sync --data-dir "$WORK/data" --json > /dev/null
  EV_MOVED="$(/boot/system/bin/renku-calendar list --data-dir "$WORK/data" --from 2026-12-28 --to 2027-01-05 --json)"
  echo "$EV_MOVED" | grep -q '"Google Standup Edited"'
  echo "$EV_MOVED" | grep -B6 -A2 '"Google Standup Edited"' | grep -q "\"calendar_id\": \"$DAV_CAL_ID\""

  # 3. Delete the moved event on iCloud/CalDAV and confirm re-sync does not resurrect it
  /boot/system/bin/renku-calendar delete --data-dir "$WORK/data" --uid "gcal-ev-1"
  /boot/system/bin/renku-calendar sync --data-dir "$WORK/data" --json > /dev/null
  EV_AFTER_DEL="$(/boot/system/bin/renku-calendar list --data-dir "$WORK/data" --from 2026-12-28 --to 2027-01-05 --json)"
  ! echo "$EV_AFTER_DEL" | grep -q '"Google Standup Edited"'

  # 4. Simulate remote deletion on another iCloud device while GUI holds stale event -> GUI sync-now must remove it!
  local SYNC_GUI_DIR="$WORK/gui_remote_del"
  rm -rf "$SYNC_GUI_DIR" && mkdir -p "$SYNC_GUI_DIR"
  chmod 0700 "$SYNC_GUI_DIR"
  /boot/system/bin/renku-calendar icloud-auth --data-dir "$SYNC_GUI_DIR" \
    --name "Apple iCloud" --email "alex@icloud.com" \
    --url "http://127.0.0.1:18443/icloud/" --password-env MOCK_ICLOUD_PASS
  /boot/system/bin/renku-calendar sync --data-dir "$SYNC_GUI_DIR" --json > /dev/null
  # Delete dav-ev-1 directly on the mock server (via CLI on $WORK/data) so $SYNC_GUI_DIR still has it cached locally
  /boot/system/bin/renku-calendar delete --data-dir "$WORK/data" --uid "dav-ev-1"
  local SYNC_ACT="$WORK/markers/cal_remote_del.actions"
  rm -f "$WORK/markers/m_remote_del.txt"
  cat > "$SYNC_ACT" <<EOF
sleep 800
cmd sync-now
sleep 1200
marker $WORK/markers/m_remote_del.txt
cmd quit
EOF
  /boot/system/apps/Calendar --data-dir "$SYNC_GUI_DIR" --date 2026-12-29 --view week --light --locale en \
    --e2e-actions "$SYNC_ACT" < /dev/null > /tmp/cal_remote_del.log 2>&1 &
  local GUI_PID=$!
  e2e_wait_proc "apps/Calendar" 15
  wait_marker "$WORK/markers/m_remote_del.txt" 20
  wait "$GUI_PID" 2>/dev/null || true
  local AFTER_GUI_SYNC
  AFTER_GUI_SYNC="$(/boot/system/bin/renku-calendar list --data-dir "$SYNC_GUI_DIR" --from 2026-12-28 --to 2027-01-05 --json)"
  ! echo "$AFTER_GUI_SYNC" | grep -q '"Release Sync (CalDAV)"'

  TASK_JSON="$(/boot/system/bin/renku-tasks list --data-dir "$WORK/data" --filter all --json)"
  echo "$TASK_JSON" | grep -q 'Verify iCloud & CalDAV VTODO sync'

  kill "$SRV_PID" 2>/dev/null || true
  wait "$SRV_PID" 2>/dev/null || true
}

case_tasks_cli_subtasks_and_completion() {
  OUT="$(/boot/system/bin/renku-tasks add --data-dir "$WORK/data" \
    --title "Finalize BeOS Release" --due 2026-12-29 --time 16:00 --priority high --flagged \
    --subtask "Verify Calendar icons" --subtask "Verify Tasks icons")"
  echo "$OUT" | grep -q "Finalize BeOS Release"
  UID_VAL="$(echo "$OUT" | sed -n 's/.*uid=\([^)]*\)).*/\1/p')"
  test -n "$UID_VAL"

  /boot/system/bin/renku-tasks done --data-dir "$WORK/data" --uid "$UID_VAL"
  /boot/system/bin/renku-tasks list --data-dir "$WORK/data" --filter completed --json | grep -q "Finalize BeOS Release"
}

case_headless_gpui_render() {
  /boot/system/apps/Calendar --demo --date 2026-12-29 --headless-frames 5
  /boot/system/apps/Tasks --demo --date 2026-12-29 --headless-frames 5
}

case_calendar_gui_light_dark_and_month() {
  # 1. Calendar Demo Week Light EN (matching approved BeOS mockup)
  /boot/system/apps/Calendar --demo --date 2026-12-29 --view week --light --locale en \
    < /dev/null > /tmp/cal_light_en.log 2>&1 &
  PID=$!
  e2e_wait_proc "apps/Calendar" 15
  sleep 2.2
  e2e_screenshot calendar_week_light_en
  hey "$CAL_SIG" quit >/dev/null 2>&1 || e2e_kill_app "apps/Calendar"
  wait "$PID" 2>/dev/null || true

  # 2. Calendar Demo Week Dark FR
  /boot/system/apps/Calendar --demo --date 2026-12-29 --view week --dark --locale fr \
    < /dev/null > /tmp/cal_dark_fr.log 2>&1 &
  PID=$!
  e2e_wait_proc "apps/Calendar" 15
  sleep 2.2
  e2e_screenshot calendar_week_dark_fr
  hey "$CAL_SIG" quit >/dev/null 2>&1 || e2e_kill_app "apps/Calendar"
  wait "$PID" 2>/dev/null || true

  # 3. Calendar Demo Month Light EN
  /boot/system/apps/Calendar --demo --date 2026-12-29 --view month --light --locale en \
    < /dev/null > /tmp/cal_month_en.log 2>&1 &
  PID=$!
  e2e_wait_proc "apps/Calendar" 15
  sleep 2.2
  e2e_screenshot calendar_month_light_en
  hey "$CAL_SIG" quit >/dev/null 2>&1 || e2e_kill_app "apps/Calendar"
  wait "$PID" 2>/dev/null || true
}

case_calendar_interactive_accounts_and_new_event() {
  local ACTIONS="$WORK/markers/cal_gui.actions"
  rm -f "$WORK/markers"/m_cal_*.txt
  cat > "$ACTIONS" <<EOF
sleep 1200
cmd accounts
sleep 500
marker $WORK/markers/m_cal_accounts.txt
sleep 1200
cmd provider-ics
sleep 200
clear
type http://127.0.0.1:18443/holidays.ics
key tab
clear
type GUI Mock ICS Feed
sleep 200
cmd connect-account
sleep 500
marker $WORK/markers/m_cal_acc_saved.txt
sleep 300
cmd new
sleep 400
type Renku GUI E2E Event
sleep 300
cmd open-date-picker
sleep 300
marker $WORK/markers/m_cal_date_picker.txt
sleep 900
cmd pick-date 2026-12-30
sleep 300
cmd open-start-picker
sleep 300
marker $WORK/markers/m_cal_time_picker.txt
sleep 900
cmd pick-start 09:30
sleep 200
cmd pick-end 11:00
sleep 200
marker $WORK/markers/m_cal_new.txt
sleep 600
key enter
sleep 500
marker $WORK/markers/m_cal_saved.txt
sleep 400
cmd quit
EOF

  /boot/system/apps/Calendar --data-dir "$WORK/data" --date 2026-12-29 --light --locale en \
    --e2e-actions "$ACTIONS" < /dev/null > /tmp/cal_interactive.log 2>&1 &
  PID=$!
  e2e_wait_proc "apps/Calendar" 15

  wait_marker "$WORK/markers/m_cal_accounts.txt" 20
  grep -q "modal=add_account" "$WORK/markers/m_cal_accounts.txt"
  e2e_screenshot calendar_modal_add_account

  wait_marker "$WORK/markers/m_cal_acc_saved.txt" 20
  grep -q "modal=none" "$WORK/markers/m_cal_acc_saved.txt"

  wait_marker "$WORK/markers/m_cal_date_picker.txt" 20
  grep -q "picker=date" "$WORK/markers/m_cal_date_picker.txt"
  e2e_screenshot calendar_modal_date_picker

  wait_marker "$WORK/markers/m_cal_time_picker.txt" 20
  grep -q "picker=start_time" "$WORK/markers/m_cal_time_picker.txt"
  e2e_screenshot calendar_modal_time_picker

  wait_marker "$WORK/markers/m_cal_new.txt" 20
  grep -q "modal=edit_event" "$WORK/markers/m_cal_new.txt"
  grep -q "draft=2026-12-30 09:30..11:00" "$WORK/markers/m_cal_new.txt"
  e2e_screenshot calendar_modal_new_event

  wait_marker "$WORK/markers/m_cal_saved.txt" 20
  grep -q "modal=none" "$WORK/markers/m_cal_saved.txt"
  wait "$PID" 2>/dev/null || true

  local ACC_JSON
  ACC_JSON="$(/boot/system/bin/renku-calendar account-list --data-dir "$WORK/data" --json)"
  echo "$ACC_JSON" | grep -q '"GUI Mock ICS Feed"'
  echo "$ACC_JSON" | grep -q 'http://127.0.0.1:18443/holidays.ics'

  local EV_JSON
  EV_JSON="$(/boot/system/bin/renku-calendar list --data-dir "$WORK/data" --from 2026-12-28 --to 2027-01-05 --json)"
  echo "$EV_JSON" | grep -q '"Renku GUI E2E Event"'
  echo "$EV_JSON" | grep -q '"2026-12-30"'
  echo "$EV_JSON" | grep -q '"09:30"'
  echo "$EV_JSON" | grep -q '"11:00"'
}

case_calendar_drag_move_and_resize_persistence() {
  local DRAG_DIR="$WORK/drag_data"
  rm -rf "$DRAG_DIR" && mkdir -p "$DRAG_DIR"
  chmod 0700 "$DRAG_DIR"

  /boot/system/bin/renku-calendar add --data-dir "$DRAG_DIR" \
    --title "Draggable Sprint Review" --date 2026-12-29 --start 14:00 --end 15:00

  local ACTIONS="$WORK/markers/cal_drag.actions"
  rm -f "$WORK/markers"/m_drag_*.txt
  cat > "$ACTIONS" <<EOF
sleep 1200
cmd drag-move-selected 2026-12-31 10:30
sleep 300
marker $WORK/markers/m_drag_moved.txt
cmd drag-resize-selected 12:15
sleep 300
marker $WORK/markers/m_drag_resized.txt
cmd drag-create 2026-12-30 13:30 15:00
sleep 300
type Drag Created Entry
sleep 200
key enter
sleep 400
marker $WORK/markers/m_drag_created.txt
sleep 400
cmd quit
EOF

  /boot/system/apps/Calendar --data-dir "$DRAG_DIR" --date 2026-12-29 --view week --light --locale en \
    --e2e-actions "$ACTIONS" < /dev/null > /tmp/cal_drag.log 2>&1 &
  PID=$!
  e2e_wait_proc "apps/Calendar" 15

  wait_marker "$WORK/markers/m_drag_moved.txt" 20
  grep -q "selected=2026-12-31 10:30..11:30" "$WORK/markers/m_drag_moved.txt"

  wait_marker "$WORK/markers/m_drag_resized.txt" 20
  grep -q "selected=2026-12-31 10:30..12:15" "$WORK/markers/m_drag_resized.txt"

  wait_marker "$WORK/markers/m_drag_created.txt" 20
  grep -q "selected=2026-12-30 13:30..15:00" "$WORK/markers/m_drag_created.txt"
  wait "$PID" 2>/dev/null || true

  local LIST_JSON
  LIST_JSON="$(/boot/system/bin/renku-calendar list --data-dir "$DRAG_DIR" --from 2026-12-28 --to 2027-01-05 --json)"
  echo "$LIST_JSON" | grep -q '"Draggable Sprint Review"'
  echo "$LIST_JSON" | grep -q '"2026-12-31"'
  echo "$LIST_JSON" | grep -q '"10:30"'
  echo "$LIST_JSON" | grep -q '"12:15"'
  echo "$LIST_JSON" | grep -q '"Drag Created Entry"'
  echo "$LIST_JSON" | grep -q '"2026-12-30"'
  echo "$LIST_JSON" | grep -q '"13:30"'
  echo "$LIST_JSON" | grep -q '"15:00"'
}

case_calendar_edit_and_delete_with_confirmation() {
  local EDIT_DIR="$WORK/edit_delete_data"
  rm -rf "$EDIT_DIR" && mkdir -p "$EDIT_DIR"
  chmod 0700 "$EDIT_DIR"

  /boot/system/bin/renku-calendar add --data-dir "$EDIT_DIR" \
    --title "Original Review" --date 2026-12-29 --start 16:00 --end 17:00

  local ACTIONS="$WORK/markers/cal_edit_del.actions"
  rm -f "$WORK/markers"/m_ed_*.txt
  cat > "$ACTIONS" <<EOF
sleep 1200
cmd edit
sleep 300
clear
type Updated Review Title
sleep 200
key enter
sleep 400
marker $WORK/markers/m_ed_edited.txt
cmd delete
sleep 400
marker $WORK/markers/m_ed_confirm_open.txt
sleep 900
cmd cancel-delete
sleep 300
marker $WORK/markers/m_ed_cancelled.txt
cmd delete
sleep 300
cmd confirm-delete
sleep 400
marker $WORK/markers/m_ed_deleted.txt
sleep 300
cmd quit
EOF

  /boot/system/apps/Calendar --data-dir "$EDIT_DIR" --date 2026-12-29 --view week --light --locale en \
    --e2e-actions "$ACTIONS" < /dev/null > /tmp/cal_edit_del.log 2>&1 &
  PID=$!
  e2e_wait_proc "apps/Calendar" 15

  wait_marker "$WORK/markers/m_ed_edited.txt" 20
  grep -q "events=1" "$WORK/markers/m_ed_edited.txt"
  /boot/system/bin/renku-calendar list --data-dir "$EDIT_DIR" --from 2026-12-28 --to 2027-01-05 --json | grep -q '"Updated Review Title"'

  wait_marker "$WORK/markers/m_ed_confirm_open.txt" 20
  grep -q "modal=confirm_delete" "$WORK/markers/m_ed_confirm_open.txt"
  e2e_screenshot calendar_modal_confirm_delete

  wait_marker "$WORK/markers/m_ed_cancelled.txt" 20
  grep -q "modal=none" "$WORK/markers/m_ed_cancelled.txt"
  grep -q "events=1" "$WORK/markers/m_ed_cancelled.txt"

  wait_marker "$WORK/markers/m_ed_deleted.txt" 20
  grep -q "modal=none" "$WORK/markers/m_ed_deleted.txt"
  grep -q "events=0" "$WORK/markers/m_ed_deleted.txt"
  wait "$PID" 2>/dev/null || true

  local AFTER_JSON
  AFTER_JSON="$(/boot/system/bin/renku-calendar list --data-dir "$EDIT_DIR" --from 2026-12-28 --to 2027-01-05 --json)"
  ! echo "$AFTER_JSON" | grep -q '"Updated Review Title"'
}

case_calendar_search_views_repeat_and_visibility() {
  local FULL_DIR="$WORK/full_features_data"
  rm -rf "$FULL_DIR" && mkdir -p "$FULL_DIR"
  chmod 0700 "$FULL_DIR"

  /boot/system/bin/renku-calendar add --data-dir "$FULL_DIR" \
    --title "December Kickoff" --date 2026-12-29 --start 09:00 --end 10:00
  /boot/system/bin/renku-calendar add --data-dir "$FULL_DIR" \
    --title "Valentine Evening Gala" --date 2027-02-14 --start 21:00 --end 22:00

  local ACTIONS="$WORK/markers/cal_full.actions"
  rm -f "$WORK/markers"/m_full_*.txt
  cat > "$ACTIONS" <<EOF
sleep 1200
cmd search Valentine
sleep 400
marker $WORK/markers/m_full_search.txt
sleep 900
cmd search-jump
sleep 300
marker $WORK/markers/m_full_jumped.txt
cmd clear-search
cmd today
cmd day
sleep 200
marker $WORK/markers/m_full_day.txt
cmd month
sleep 200
cmd year
sleep 200
cmd week
cmd new
sleep 300
type Weekly Standup
cmd set-repeat weekly
cmd set-alert 30
sleep 200
key enter
sleep 400
marker $WORK/markers/m_full_created.txt
sleep 300
cmd quit
EOF

  /boot/system/apps/Calendar --data-dir "$FULL_DIR" --date 2026-12-29 --view week --light --locale en \
    --e2e-actions "$ACTIONS" < /dev/null > /tmp/cal_full.log 2>&1 &
  PID=$!
  e2e_wait_proc "apps/Calendar" 15

  wait_marker "$WORK/markers/m_full_search.txt" 20
  grep -q "search_hits=1" "$WORK/markers/m_full_search.txt"
  e2e_screenshot calendar_search_results

  wait_marker "$WORK/markers/m_full_jumped.txt" 20
  grep -q "focus=2027-02-14" "$WORK/markers/m_full_jumped.txt"
  grep -q "selected=2027-02-14 21:00..22:00" "$WORK/markers/m_full_jumped.txt"

  wait_marker "$WORK/markers/m_full_day.txt" 20
  grep -q "view=day" "$WORK/markers/m_full_day.txt"

  wait_marker "$WORK/markers/m_full_created.txt" 20
  grep -q "events=3" "$WORK/markers/m_full_created.txt"
  wait "$PID" 2>/dev/null || true

  # Verify recurring event + 30m VALARM persisted to RFC 5545 .ics
  grep -q "RRULE:FREQ=WEEKLY" "$FULL_DIR"/calendars/*.ics
  grep -q "TRIGGER:-PT30M" "$FULL_DIR"/calendars/*.ics
}

case_tasks_gui_light_dark_and_quick_add() {
  # 1. Tasks Demo Light EN (matching approved BeOS mockup)
  /boot/system/apps/Tasks --demo --date 2026-12-29 --light --locale en \
    < /dev/null > /tmp/tasks_light_en.log 2>&1 &
  PID=$!
  e2e_wait_proc "apps/Tasks" 15
  sleep 2.2
  e2e_screenshot tasks_today_light_en
  hey "$TASKS_SIG" quit >/dev/null 2>&1 || e2e_kill_app "apps/Tasks"
  wait "$PID" 2>/dev/null || true

  # 2. Tasks Demo Dark FR
  /boot/system/apps/Tasks --demo --date 2026-12-29 --dark --locale fr \
    < /dev/null > /tmp/tasks_dark_fr.log 2>&1 &
  PID=$!
  e2e_wait_proc "apps/Tasks" 15
  sleep 2.2
  e2e_screenshot tasks_today_dark_fr
  hey "$TASKS_SIG" quit >/dev/null 2>&1 || e2e_kill_app "apps/Tasks"
  wait "$PID" 2>/dev/null || true

  # 3. Tasks interactive quick-add persisted to RFC 5545 VTODO on disk
  local ACTIONS="$WORK/markers/tasks_gui.actions"
  rm -f "$WORK/markers"/m_tasks_*.txt
  cat > "$ACTIONS" <<EOF
sleep 1200
cmd quick-add
type GUI Quick Added Task
key enter
sleep 500
marker $WORK/markers/m_tasks_saved.txt
sleep 400
cmd quit
EOF

  /boot/system/apps/Tasks --data-dir "$WORK/data" --date 2026-12-29 --light --locale en \
    --e2e-actions "$ACTIONS" < /dev/null > /tmp/tasks_interactive.log 2>&1 &
  PID=$!
  e2e_wait_proc "apps/Tasks" 15

  wait_marker "$WORK/markers/m_tasks_saved.txt" 20
  wait "$PID" 2>/dev/null || true

  /boot/system/bin/renku-tasks list --data-dir "$WORK/data" --filter all --json | grep -q "GUI Quick Added Task"
}

case_tasks_interactive_crud_lists_subtasks_and_confirm_delete() {
  local TASKS_DIR="$WORK/tasks_full_data"
  rm -rf "$TASKS_DIR" && mkdir -p "$TASKS_DIR"
  chmod 0700 "$TASKS_DIR"

  /boot/system/bin/renku-tasks add --data-dir "$TASKS_DIR" \
    --title "Disposable Task" --due 2026-12-29 >/dev/null

  local ACTIONS="$WORK/markers/tasks_full.actions"
  rm -f "$WORK/markers"/m_tfull_*.txt
  cat > "$ACTIONS" <<EOF
sleep 1200
cmd add-list
sleep 300
type Release Prep
key enter
sleep 400
marker $WORK/markers/m_tfull_list.txt
cmd today
sleep 200
cmd new
sleep 300
type Draft Release Notes
cmd priority high
cmd set-list Release Prep
sleep 200
key enter
sleep 400
marker $WORK/markers/m_tfull_created.txt
cmd edit
sleep 300
clear
type Finalize Release Notes
sleep 200
key enter
sleep 400
cmd subtask-add
type Verify VTODO round-trip
key enter
sleep 300
cmd toggle-subtask 0
sleep 200
cmd priority low
sleep 200
cmd priority high
sleep 200
cmd toggle-done
sleep 400
marker $WORK/markers/m_tfull_completed.txt
cmd select-task Disposable Task
sleep 200
cmd delete
sleep 400
marker $WORK/markers/m_tfull_confirm_open.txt
sleep 900
cmd cancel-delete
sleep 300
marker $WORK/markers/m_tfull_cancelled.txt
cmd delete
sleep 300
cmd confirm-delete
sleep 400
marker $WORK/markers/m_tfull_deleted.txt
sleep 300
cmd quit
EOF

  /boot/system/apps/Tasks --data-dir "$TASKS_DIR" --date 2026-12-29 --light --locale en \
    --e2e-actions "$ACTIONS" < /dev/null > /tmp/tasks_full.log 2>&1 &
  PID=$!
  e2e_wait_proc "apps/Tasks" 15

  wait_marker "$WORK/markers/m_tfull_list.txt" 20
  grep -q "modal=none" "$WORK/markers/m_tfull_list.txt"

  wait_marker "$WORK/markers/m_tfull_created.txt" 20
  grep -q "tasks=2" "$WORK/markers/m_tfull_created.txt"

  wait_marker "$WORK/markers/m_tfull_completed.txt" 20
  grep -q "completed=1" "$WORK/markers/m_tfull_completed.txt"

  wait_marker "$WORK/markers/m_tfull_confirm_open.txt" 20
  grep -q "modal=confirm_delete" "$WORK/markers/m_tfull_confirm_open.txt"
  e2e_screenshot tasks_modal_confirm_delete

  wait_marker "$WORK/markers/m_tfull_cancelled.txt" 20
  grep -q "modal=none" "$WORK/markers/m_tfull_cancelled.txt"
  grep -q "tasks=2" "$WORK/markers/m_tfull_cancelled.txt"

  wait_marker "$WORK/markers/m_tfull_deleted.txt" 20
  grep -q "modal=none" "$WORK/markers/m_tfull_deleted.txt"
  grep -q "tasks=1" "$WORK/markers/m_tfull_deleted.txt"
  wait "$PID" 2>/dev/null || true

  # Verify VTODO & custom list persistence on disk via renku-tasks CLI
  /boot/system/bin/renku-tasks lists --data-dir "$TASKS_DIR" --json | grep -q '"Release Prep"'
  local DONE_JSON OPEN_JSON
  DONE_JSON="$(/boot/system/bin/renku-tasks list --data-dir "$TASKS_DIR" --filter completed --json)"
  OPEN_JSON="$(/boot/system/bin/renku-tasks list --data-dir "$TASKS_DIR" --filter all --json)"
  echo "$DONE_JSON" | grep -q '"Finalize Release Notes"'
  echo "$DONE_JSON" | grep -q '"Verify VTODO round-trip"'
  echo "$DONE_JSON" | grep -q '"completed": true'
  ! echo "$DONE_JSON" | grep -q '"Disposable Task"'
  ! echo "$OPEN_JSON" | grep -q '"Disposable Task"'
}

case_passwords_vault_on_demand_unlock_prompt_and_sync() {
  local VDATA="$WORK/vault_cal_data"
  local PW_SOCK="$WORK/mock_passwords.sock"
  local UNLOCK_SIG="$WORK/mock_passwords_unlocked"
  local PROMPT_LOG="$WORK/mock_prompt_calls.log"
  local PROMPT_BIN="$WORK/mock_unlock_prompt.sh"
  rm -rf "$VDATA" "$PW_SOCK" "$UNLOCK_SIG" "$PROMPT_LOG" "$PROMPT_BIN"
  mkdir -p "$VDATA"

  # Executable mock Passwords --unlock-prompt binary: verifies exact args and unlocks daemon
  cat > "$PROMPT_BIN" <<EOF
#!/bin/sh
echo "\$*" >> "$PROMPT_LOG"
case "\$*" in
  *"--unlock-prompt"*"--for-app RenkuCalendar"*)
    touch "$UNLOCK_SIG"
    exit 0
    ;;
  *)
    exit 2
    ;;
esac
EOF
  chmod 0700 "$PROMPT_BIN"

  /boot/system/bin/renku-calendar mock-sync-server --port 18444 --duration-secs 30 > /tmp/cal_mock_srv2.log 2>&1 &
  local SYNC_PID=$!
  /boot/system/bin/renku-calendar mock-passwords-server \
    --socket "$PW_SOCK" --unlock-signal "$UNLOCK_SIG" --duration-secs 30 > /tmp/cal_mock_pw.log 2>&1 &
  local PW_PID=$!
  for _ in $(seq 1 25); do [ -S "$PW_SOCK" ] && break; sleep 0.2; done
  test -S "$PW_SOCK"

  # 1. Vault starts locked -> icloud-auth must automatically pop --unlock-prompt --for-app RenkuCalendar
  RENKU_PASSWORDS_SOCKET="$PW_SOCK" RENKU_PASSWORDS_BIN="$PROMPT_BIN" RENKU_PASSWORDS_NO_PROMPT=0 \
    /boot/system/bin/renku-calendar icloud-auth --data-dir "$VDATA" \
      --name "Apple iCloud Vault" --email "alex@icloud.com" \
      --url "http://127.0.0.1:18444/icloud/" --password-env MOCK_ICLOUD_PASS

  grep -q -- "--unlock-prompt --for-app RenkuCalendar" "$PROMPT_LOG"
  # Secrets must live in Passwords vault (zero plaintext secret files on disk!)
  test -f "$VDATA/.passwords_vault_active"
  test ! -e "$VDATA/icloud.json"
  test ! -e "$VDATA/credentials.json"

  # 2. Subsequent sync uses the already-unlocked vault without prompting again
  local CALLS_BEFORE
  CALLS_BEFORE="$(wc -l < "$PROMPT_LOG")"
  RENKU_PASSWORDS_SOCKET="$PW_SOCK" RENKU_PASSWORDS_BIN="$PROMPT_BIN" RENKU_PASSWORDS_NO_PROMPT=0 \
    /boot/system/bin/renku-calendar sync --data-dir "$VDATA" --json | grep -q '"provider": "icloud"'
  local CALLS_AFTER
  CALLS_AFTER="$(wc -l < "$PROMPT_LOG")"
  test "$CALLS_BEFORE" -eq "$CALLS_AFTER"

  # 3. Relock daemon + simulate user clicking Cancel -> sync must fail without plaintext downgrade
  rm -f "$UNLOCK_SIG"
  local CANCEL_BIN="$WORK/mock_cancel_prompt.sh"
  printf '#!/bin/sh\nexit 1\n' > "$CANCEL_BIN"
  chmod 0700 "$CANCEL_BIN"
  ! RENKU_PASSWORDS_SOCKET="$PW_SOCK" RENKU_PASSWORDS_BIN="$CANCEL_BIN" RENKU_PASSWORDS_NO_PROMPT=0 \
    /boot/system/bin/renku-calendar sync --data-dir "$VDATA" >/dev/null 2>&1
  test ! -e "$VDATA/icloud.json"
  test ! -e "$VDATA/credentials.json"

  kill "$PW_PID" "$SYNC_PID" 2>/dev/null || true
  wait "$PW_PID" "$SYNC_PID" 2>/dev/null || true
}

case_calendar_and_tasks_reminders_daemon_and_notify() {
  local RDATA="$WORK/reminders_data"
  local NOTIFY_LOG="$WORK/notify_calls.log"
  local NOTIFY_BIN="$WORK/mock_notify.sh"
  rm -rf "$RDATA" "$NOTIFY_LOG" "$NOTIFY_BIN"
  mkdir -p "$RDATA"

  cat > "$NOTIFY_BIN" <<EOF
#!/bin/sh
printf '%s\n' "\$*" >> "$NOTIFY_LOG"
if [ -x /boot/system/bin/notify ]; then
  /boot/system/bin/notify "\$@" >/dev/null 2>&1 || true
fi
exit 0
EOF
  chmod 0700 "$NOTIFY_BIN"

  # 1. Create Calendar event (14:00, 15m alert -> 13:45), active Task (14:00, 15m alert -> 13:45),
  #    and a completed Task (must NEVER fire!)
  local EV_OUT EV_UID DONE_OUT DONE_UID
  EV_OUT="$(/boot/system/bin/renku-calendar add --data-dir "$RDATA" \
    --title "E2E Reminder Meeting" --date 2026-12-31 --start 14:00 --end 15:00 \
    --location "Renku Lab" --alert 15)"
  EV_UID="$(echo "$EV_OUT" | sed -n 's/.*uid=\([^)]*\)).*/\1/p')"
  test -n "$EV_UID"

  /boot/system/bin/renku-tasks add --data-dir "$RDATA" \
    --title "E2E Reminder Task" --due 2026-12-31 --time 14:00 --alert 15 --priority high

  DONE_OUT="$(/boot/system/bin/renku-tasks add --data-dir "$RDATA" \
    --title "Completed Silent Task" --due 2026-12-31 --time 14:00 --alert 15)"
  DONE_UID="$(echo "$DONE_OUT" | sed -n 's/.*uid=\([^)]*\)).*/\1/p')"
  test -n "$DONE_UID"
  /boot/system/bin/renku-tasks done --data-dir "$RDATA" --uid "$DONE_UID"

  # Verify VTODO VALARM was persisted to .ics on disk
  grep -rq "TRIGGER:-PT15M" "$RDATA/tasks"

  # 2. Before trigger time (13:40) -> 0 reminders fire
  local BEFORE_JSON
  BEFORE_JSON="$(RENKU_NOTIFY_BIN="$NOTIFY_BIN" /boot/system/bin/renku-calendar check-reminders \
    --data-dir "$RDATA" --now 2026-12-31T13:40 --json)"
  echo "$BEFORE_JSON" | grep -q "^\[\]$"
  test ! -s "$NOTIFY_LOG"

  # 3. At 13:45 -> BOTH Calendar event and incomplete Task fire; completed Task stays silent
  RENKU_NOTIFY_BIN="$NOTIFY_BIN" /boot/system/bin/renku-calendar check-reminders \
    --data-dir "$RDATA" --now 2026-12-31T13:45 --json > "$WORK/rem_1345.json"
  grep -q "E2E Reminder Meeting" "$NOTIFY_LOG"
  grep -q -- "--group Calendar" "$NOTIFY_LOG"
  grep -q -- "--onClickApp application/x-vnd.RenkuOS-Calendar" "$NOTIFY_LOG"
  grep -q "Renku Lab" "$NOTIFY_LOG"
  grep -q "E2E Reminder Task" "$NOTIFY_LOG"
  grep -q -- "--group Tasks" "$NOTIFY_LOG"
  grep -q -- "--onClickApp application/x-vnd.RenkuOS-Tasks" "$NOTIFY_LOG"
  ! grep -q "Completed Silent Task" "$NOTIFY_LOG"
  test -f "$RDATA/reminders_fired.json"

  # 4. Re-checking at 13:46 fires 0 duplicates
  local LINES_BEFORE LINES_AFTER
  LINES_BEFORE="$(wc -l < "$NOTIFY_LOG")"
  RENKU_NOTIFY_BIN="$NOTIFY_BIN" /boot/system/bin/renku-calendar check-reminders \
    --data-dir "$RDATA" --now 2026-12-31T13:46 --json | grep -q "^\[\]$"
  LINES_AFTER="$(wc -l < "$NOTIFY_LOG")"
  test "$LINES_BEFORE" -eq "$LINES_AFTER"

  # 5. Rescheduling the Calendar event to 16:00 re-arms its reminder for 15:45
  /boot/system/bin/renku-calendar edit --data-dir "$RDATA" \
    --uid "$EV_UID" --start 16:00 --end 17:00
  RENKU_NOTIFY_BIN="$NOTIFY_BIN" /boot/system/bin/renku-calendar check-reminders \
    --data-dir "$RDATA" --now 2026-12-31T15:45 --json | grep -q "E2E Reminder Meeting"
  local LINES_REARMED
  LINES_REARMED="$(wc -l < "$NOTIFY_LOG")"
  test "$LINES_REARMED" -gt "$LINES_AFTER"

  # 6. Background reminder daemon runs cleanly and exits after --duration-secs
  RENKU_NOTIFY_BIN="$NOTIFY_BIN" /boot/system/bin/renku-calendar reminder-daemon \
    --data-dir "$RDATA" --interval-secs 1 --duration-secs 2
}

case_pillars_1_2_3_gui_and_widget_e2e() {
  local PDATA="$WORK/pillars_data"
  rm -rf "$PDATA"
  mkdir -p "$PDATA"

  # 1. Verify Control Center "Up Next" widget binary is installed & renders live upcoming JSON
  local WIDGET_BIN="/boot/system/add-ons/RenkuShell/ControlCenter/renku-calendar-widget"
  test -x "$WIDGET_BIN"

  # Seed recurring event (with attendee + meeting URL) and a dated task via CLI
  /boot/system/bin/renku-calendar add --data-dir "$PDATA" \
    --title "Daily Standup" --date 2026-12-29 --start 10:00 --end 10:30 \
    --rrule FREQ=DAILY --location "https://meet.google.com/abc-defg-hij"
  local TASK_OUT TASK_UID
  TASK_OUT="$(/boot/system/bin/renku-tasks add --data-dir "$PDATA" \
    --title "Grid Task Pill" --due 2026-12-29 --time 11:00)"
  TASK_UID="$(echo "$TASK_OUT" | sed -n 's/.*uid=\([^)]*\)).*/\1/p')"
  test -n "$TASK_UID"

  # Add a self attendee to the seeded recurring event so RSVP buttons appear in Inspector
  for ics_f in "$PDATA"/calendars/*.ics; do
    if grep -q "Daily Standup" "$ics_f"; then
      awk '{
        if (!done && $0 ~ /^END:VEVENT/) {
          printf "ATTENDEE;PARTSTAT=NEEDS-ACTION;CN=\"Alex\";X-RENKU-SELF=1:mailto:alex@renku.dev\r\n"
          printf "X-RENKU-MEETING-URL:https://meet.google.com/abc-defg-hij\r\n"
          done = 1
        }
        print
      }' "$ics_f" > "${ics_f}.tmp" && mv "${ics_f}.tmp" "$ics_f"
    fi
  done

  local WIDGET_JSON
  WIDGET_JSON="$(RENKU_CALENDAR_NO_LAUNCH=1 "$WIDGET_BIN" --data-dir "$PDATA" --render)"
  echo "$WIDGET_JSON" | grep -q '"id":"renku-calendar"'
  echo "$WIDGET_JSON" | grep -q '"surface":"both"'

  # Prepare external .ics file for Import Preview modal
  local INVITE_ICS="$WORK/external_invite.ics"
  cat > "$INVITE_ICS" << 'EOF'
BEGIN:VCALENDAR
VERSION:2.0
BEGIN:VEVENT
UID:e2e-ext-invite-1
DTSTART;TZID=Europe/Paris:20261230T150000
DTEND;TZID=Europe/Paris:20261230T160000
SUMMARY:Partner Sync Invite
LOCATION:https://acme.zoom.us/j/987654321
END:VEVENT
END:VCALENDAR
EOF

  # 2. Drive GUI flows: multi-day + TZ + Participants edit + Undo/Redo, recurring EXDATE + RSVP (Accept/Maybe/Decline), local cal, Manage Accounts, .ics import, Tasks on grid
  local ACT="$WORK/pillars_actions.txt"
  local M1="$WORK/pillars_m1.txt"
  local M2="$WORK/pillars_m2.txt"
  local M3="$WORK/pillars_m3.txt"
  local M_RSVP="$WORK/pillars_m_rsvp.txt"
  rm -f "$M1" "$M2" "$M3" "$M_RSVP"
  cat > "$ACT" << EOF
sleep 900
cmd rsvp-maybe
sleep 150
cmd rsvp-decline
sleep 150
cmd rsvp-accept
cmd delete
sleep 250
cmd confirm-delete-this-only
sleep 250
cmd new
sleep 250
type Multi-Day Trip
cmd set-end-date 2026-12-31
cmd set-tz Europe/Paris
cmd add-attendee teammate@renku.dev
cmd add-attendee dropme@renku.dev
cmd remove-attendee dropme@renku.dev
key enter
sleep 300
cmd rsvp-maybe
sleep 200
marker $M_RSVP
cmd undo
sleep 150
cmd undo
sleep 200
marker $M1
cmd redo
sleep 150
cmd redo
sleep 250
cmd new-local-calendar
sleep 250
type Side Projects
cmd save-local-calendar
sleep 250
cmd open-ics $INVITE_ICS
sleep 350
marker $M2
cmd confirm-import
sleep 300
cmd toggle-task $TASK_UID
sleep 250
cmd manage-accounts
sleep 350
marker $M3
sleep 2500
cmd close-modal
sleep 200
cmd quit
EOF

  /boot/system/apps/Calendar \
    --data-dir "$PDATA" --date 2026-12-29 --view week \
    --e2e-actions "$ACT" > "$WORK/pillars_gui.log" 2>&1 &
  local PID=$!
  wait_marker "$M3" 35
  e2e_screenshot "calendar_pillars_active" || true
  wait "$PID" 2>/dev/null || true

  # Verify markers & on-disk persistence across all 3 pillars + Participants & RSVP
  test -f "$M_RSVP" && grep -q "attendees=2 rsvp=maybe" "$M_RSVP"
  test -f "$M1" && grep -q "events=1 " "$M1"
  test -f "$M2" && grep -q "modal=import_ics" "$M2"
  test -f "$M3" && grep -q "modal=manage_accounts" "$M3"
  grep -rq "Multi-Day Trip" "$PDATA/calendars"
  grep -rq "TZID=Europe/Paris" "$PDATA/calendars"
  grep -rq "teammate@renku.dev" "$PDATA/calendars"
  ! grep -rq "dropme@renku.dev" "$PDATA/calendars"
  grep -rq "PARTSTAT=TENTATIVE" "$PDATA/calendars"
  grep -rq "EXDATE:20261229T100000" "$PDATA/calendars"
  grep -rq "PARTSTAT=ACCEPTED" "$PDATA/calendars"
  grep -rq "Partner Sync Invite" "$PDATA/calendars"
  grep -q "Side Projects" "$PDATA/index.json"
  grep -rq "STATUS:COMPLETED" "$PDATA/tasks"

  # 3. Verify opening Calendar directly with a positional .ics file opens Import Preview modal
  local ACT2="$WORK/pillars_cli_ics.txt"
  local M4="$WORK/pillars_m4.txt"
  rm -f "$M4"
  cat > "$ACT2" << EOF
sleep 700
marker $M4
cmd quit
EOF
  /boot/system/apps/Calendar \
    --data-dir "$PDATA" --date 2026-12-29 --view week \
    --e2e-actions "$ACT2" "$INVITE_ICS" > "$WORK/pillars_cli_ics.log" 2>&1 &
  PID=$!
  wait_marker "$M4" 25
  wait "$PID" 2>/dev/null || true
  test -f "$M4" && grep -q "modal=import_ics" "$M4"
}

e2e_run "Binaries, CLI --help, raw-secret rejection & SpotLight plugin" case_binaries_cli_and_spotlight
e2e_run "Calendar CRUD, RRULE recurrence & RFC 5545 .ics import/export" case_calendar_crud_rrule_and_ics
e2e_run "Live mock Google Calendar, Apple iCloud CalDAV (VEVENT+VTODO) & ICS sync" case_live_mock_google_icloud_caldav_sync
e2e_run "Tasks CLI CRUD, subtasks & completion round-trip" case_tasks_cli_subtasks_and_completion
e2e_run "Headless GPUI software render (Calendar + Tasks)" case_headless_gpui_render
e2e_run "Calendar GUI Week (Light EN & Dark FR) & Month screenshots" case_calendar_gui_light_dark_and_month
e2e_run "Calendar interactive Add Account submit & New Event ICS persistence" case_calendar_interactive_accounts_and_new_event
e2e_run "Calendar drag-and-drop move & resize ICS persistence" case_calendar_drag_move_and_resize_persistence
e2e_run "Calendar Edit Event & Delete Event confirmation warning + ICS persistence" case_calendar_edit_and_delete_with_confirmation
e2e_run "Calendar global Search jump, Day/Month/Year views, Repeat & Alert persistence" case_calendar_search_views_repeat_and_visibility
e2e_run "Tasks GUI Today (Light EN & Dark FR) & interactive Quick-Add persistence" case_tasks_gui_light_dark_and_quick_add
e2e_run "Tasks interactive New/Edit, Subtasks, Priority, Complete, Add List & Confirm-Delete VTODO persistence" case_tasks_interactive_crud_lists_subtasks_and_confirm_delete
e2e_run "RenkuPasswords on-demand --unlock-prompt, vault-only iCloud sync & locked-vault guard" case_passwords_vault_on_demand_unlock_prompt_and_sync
e2e_run "Calendar & Tasks VALARM reminders, native Haiku notify delivery, dedup, re-arm & daemon" case_calendar_and_tasks_reminders_daemon_and_notify
e2e_run "Pillars 1-3: Manage Accounts, Local Cal CRUD, Multi-Day/TZ/EXDATE/RSVP, Undo/Redo, .ics Import, Grid Tasks & CC Widget" case_pillars_1_2_3_gui_and_widget_e2e
