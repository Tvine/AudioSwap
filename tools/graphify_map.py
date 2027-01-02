"""Rebuild AudioSwap's local Graphify index. Python 3.10+ and graphifyy 0.9.140."""
import json
import os
import re
import subprocess
from collections import Counter, defaultdict
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "graphify-out"
KT = "android_app_src_main_java_dev_tvine_audioswap_"
JNI = "src_android_java_dev_tvine_audioswap_native_"

# Rust method dispatch, function pointers and the Kotlin/JNI boundary can be
# invisible to the AST extractor. Require both endpoints and a source anchor.
CALLS = [
    ("windows_capture_record", "windows_packetizer_packetizer_push", "packets.push("),
    ("windows_capture_record", "src_server_sender_send", "sender.send(block)"),
    ("src_server_sender_send", "src_server_sender_transmit", "self.transmit(n, pcm)"),
    ("src_server_sender_send", "src_repair_encoder_encode", "encoder.encode("),
    ("src_repair_encoder_encode", "src_repair_sliding_window_schedule", "window.schedule("),
    ("src_server_sender_transmit", "src_lib_session_seal", "self.session.seal("),
    ("src_server_sender_transmit", "src_history_history_insert", ".insert(id, bytes,"),
    ("src_server_server_connect", "src_history_history_take", ".take(id, Instant::now())"),
    ("src_server_server_connect", "src_server_push_server_push_audio", "self.push_audio("),
    ("src_client_stream", "src_client_push_receive_audio", "push::receive_audio("),
    ("src_client_stream", "src_client_batch_deliver", "batch.deliver("),
    ("src_client_stream", "src_audio_queue_push", "queue.push(seq, pcm)"),
    ("src_client_stream", "src_audio_queue_tick", "queue.tick(now)"),
    ("src_client_stream", "src_client_health_poll", "health.poll("),
    ("src_client_health_poll", "src_audio_queue_probe_slack", "queue.probe_slack("),
    ("src_client_health_poll", "src_audio_queue_request_missing", "queue.request_missing("),
    ("src_client_batch_deliver_at", "src_audio_queue_push_at", "queue.push_at("),
    ("src_client_batch_deliver_at", "src_audio_queue_repaired_ahead", "queue.repaired_ahead("),
    ("src_audio_queue_tick", "src_audio_ring_remaining", "r.remaining(now, 0)"),
    ("src_audio_queue_drain_until", "src_audio_queue_commit", "self.commit("),
    ("src_audio_renderer_render_at", "src_audio_bridge_bridge_cover_probe", "self.bridge.cover_probe("),
    ("src_audio_renderer_render_at", "src_audio_bridge_bridge_anticipate", "self.bridge.anticipate("),
    ("src_audio_renderer_render_at", "src_audio_bridge_bridge_prepare", "self.bridge.prepare("),
    ("src_audio_renderer_render_at", "src_audio_callbackgroups_observe", "self.groups.observe("),
    ("src_android_render", "src_audio_renderer_render", "c.renderer.get()).render("),
    (JNI + "start", "src_client_run", "client::run("),
    (JNI + "report", "src_journal_journal_export", "log.export("),
    ("src_journal_journal_export", "src_journal_report_write", "report::write("),
    ("src_journal_worker", "src_journal_store_store_append", "store.append("),
]

# Connections through the network, shared PCM and native callbacks. These
# are data-flow edges, not direct function calls.
FLOWS = [
    ("src_server_sender_transmit", "src_client_stream", "self.udp.send(&bytes)", "sends_udp"),
    ("src_server_server_connect", "src_client_stream", "tls.write_all(&record)", "sends_repairs"),
    ("src_server_push_server_push_audio", "src_client_push_receive_audio",
     "tls.conn.writer().write_all(&record)", "sends_tcp"),
    ("src_audio_queue_commit", "src_audio_renderer_render_at", ".store(stamp |", "feeds_pcm"),
    ("src_android_stream_open", "src_android_render", "AAudioStreamBuilder_setDataCallback(", "registers"),
]

# Name communities from their members, never from unstable cluster numbers.
NAMES = {
    "windows_desktop": "Интерфейс Windows",
    "windows_capture": "Захват WASAPI",
    "windows_packetizer": "Пакеты PCM",
    "src_client": "Соединение и контроль потерь",
    "src_client_output": "Запуск аудиовыхода",
    "src_client_push": "Приём TCP",
    "src_client_recovery_tests": "Тесты восстановления",
    "src_server": "Передача с ПК",
    "src_server_push": "Поток TCP",
    "src_history": "Кэш повторов",
    "src_journal": "Журнал диагностики",
    "src_journal_store": "Хранение журнала",
    "src_journal_report": "Экспорт отчёта",
    "src_journal_tests": "Тесты журнала",
    "src_repair": "Кодирование FEC",
    "src_repair_dual": "Математика FEC",
    "src_repair_sliding": "Скользящее окно FEC",
    "src_repair_feedback": "Адаптация FEC",
    "src_adaptive": "Задержка и маршруты",
    "src_audio": "Воспроизведение PCM",
    "src_audio_queue": "Очередь и сроки доставки",
    "src_audio_ring": "Кольцевой буфер",
    "src_audio_renderer": "Рендеринг звука",
    "src_audio_conceal": "Маскировка пропусков",
    "src_audio_conceal_predict": "Прогноз сигнала",
    "src_audio_resample": "Ресемплинг",
    "src_audio_bridge": "Сглаживание пауз",
    "src_audio_clock_tests": "Тесты синхронизации",
    "src_audio_fec_tests": "Тесты FEC",
    "src_tests": "Сетевые испытания",
    "src_android": "Вывод Android AAudio",
    "src_lib": "Протокол и устройства",
    "src_lib_app": "Состояние сеанса",
    "src_lib_reply": "Ответы сервера",
    KT + "mainactivity": "Экран Android",
    KT + "mainactivity_mainactivity": "Жизненный цикл Android",
    KT + "playerservice": "Служба Android",
    KT + "playerservice_playerservice": "Аудиофокус и Bluetooth",
    KT + "playerservice_native": "Вызовы JNI",
    "android_build_rust": "Сборка Rust для Android",
    "android_gradlew": "Запуск Gradle",
    "tools_icons": "Значки приложения",
    "android_app_build": "Сборка APK",
    "android_build": "Настройки Gradle",
    "android_settings": "Модули Android",
    "crate:audioswap": "Пакет Cargo",
    "pkg_audioswap": "Пакет Cargo",
    "src_server_server": "Сопряжение и доверие",
}


def run(*args):
    subprocess.run(["graphify", *args], cwd=ROOT, check=True,
                   env={**os.environ, "CARGO_NET_OFFLINE": "true"})


def save(path, data):
    path.write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")


def bridge(graph):
    nodes = {n["id"]: n for n in graph["nodes"]}
    edges = graph["links"]
    edges[:] = [e for e in edges if e.get("_origin") != "audioswap"]
    seen = {frozenset((e["source"], e["target"])) for e in edges}
    jni = [(KT + "playerservice_native_" + name, JNI + name, "fun " + name + "(", "implemented_by")
           for name in ("focus", "report", "routes", "search", "start", "status", "stop")]
    calls = [(src, dst, anchor, "calls") for src, dst, anchor in CALLS]
    for src, dst, anchor, relation in calls + jni + FLOWS:
        pair = frozenset((src, dst))
        if pair in seen:
            continue
        if not {src, dst} <= nodes.keys():
            print("Check symbol names", src, dst)
            continue
        node = nodes[src]
        file = node["source_file"]
        lines = (ROOT / file).read_text(encoding="utf-8").splitlines()
        first = int(node["source_location"][1:]) - 1
        indent = len(lines[first]) - len(lines[first].lstrip())
        # Stop at the closing brace, before a similar call in a later test.
        end = next((i for i in range(first + 1, len(lines))
                    if lines[i] == " " * indent + "}"), len(lines))
        line = next((i + 1 for i in range(first, end) if anchor in lines[i]), None)
        if not line:
            print("Check source anchor", file, anchor)
            continue
        edges.append(dict(source=src, target=dst, relation=relation, confidence="INFERRED",
                          confidence_score=0.95, weight=1.0, source_file=file,
                          source_location=f"L{line}", _origin="audioswap"))
        seen.add(pair)


def label(graph):
    counts = defaultdict(Counter)
    prefixes = sorted(NAMES, key=len, reverse=True)
    for node in graph["nodes"]:
        cluster = counts[node["community"]]
        for key in prefixes:
            if node["id"] == key or node["id"].startswith(key + "_"):
                cluster[NAMES[key]] += 1
                break
    labels = {n: c.most_common(1)[0][0] if c else f"Модуль {n}" for n, c in counts.items()}
    anchors = {
        "src_client_discover": "Поиск ПК",
        "src_audio_queue": "Очередь и воспроизведение PCM",
        KT + "mainactivity_dashboard": "Панель управления Android",
    }
    for node in graph["nodes"]:
        if node["id"] in anchors:
            labels[node["community"]] = anchors[node["id"]]
    for node in graph["nodes"]:
        node["community_name"] = labels[node["community"]]
    save(OUT / ".graphify_labels.json", labels)
    report = OUT / "GRAPH_REPORT.md"
    content = re.sub(r"\bCommunity (\d+)\b", lambda m: labels[int(m[1])],
                     report.read_text(encoding="utf-8"))
    content = re.sub(r'^### (.+) - "\1"$', r"### \1", content, flags=re.MULTILINE)
    report.write_text(content.replace("graphify update .", "python3 tools/graphify_map.py"),
                      encoding="utf-8")
    print(len(graph["nodes"]), "nodes,", len(graph["links"]), "links,", len(labels), "groups")


if __name__ == "__main__":
    # Reconnect all files even after deleting a method. --force bypasses
    # the graph merge but still reuses Graphify's per-file AST cache.
    run("extract", ".", "--code-only", "--max-workers", "2", "--cargo", "--force")
    path = OUT / "graph.json"
    data = json.loads(path.read_text(encoding="utf-8"))
    bridge(data)
    save(path, data)
    # cluster-only reuses an existing label file even with --no-label.
    # This project derives labels from the new group membership every run.
    (OUT / ".graphify_labels.json").unlink(missing_ok=True)
    run("cluster-only", ".", "--no-label", "--no-viz")
    data = json.loads(path.read_text(encoding="utf-8"))
    label(data)
    save(path, data)
    run("export", "html", "--labels", str(OUT / ".graphify_labels.json"))
