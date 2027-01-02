package dev.tvine.audioswap

import android.Manifest
import android.content.ClipData
import android.content.Context
import android.widget.Toast
import androidx.core.content.FileProvider
import java.io.File
import android.content.Intent
import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.SystemBarStyle
import androidx.compose.animation.Crossfade
import androidx.compose.animation.animateContentSize
import androidx.compose.animation.core.tween
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.contentDescription
import androidx.core.content.edit
import androidx.compose.foundation.*
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.*
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import kotlinx.coroutines.*
import org.json.JSONArray
import org.json.JSONObject
import kotlin.math.*

private val Ink = Color.Black
private val SurfaceBlack = Color(0xff101010)
private val Raised = Color(0xff1c1c1c)
private val Divider = Color(0xff292929)
private val Dim = Color(0xff999999)
private val White = Color.White
private val Rounded = RoundedCornerShape(22.dp)
private val Mono = darkColorScheme(
    primary = White, onPrimary = Ink, primaryContainer = Raised, onPrimaryContainer = White,
    secondary = White, onSecondary = Ink, secondaryContainer = Raised, onSecondaryContainer = White,
    background = Ink, onBackground = White, surface = SurfaceBlack, surfaceTint = Color.Transparent,
    onSurface = White, onSurfaceVariant = Dim, surfaceVariant = Raised, outline = Dim,
    outlineVariant = Divider, error = White, onError = Ink, surfaceContainerHigh = Raised
)

class MainActivity : ComponentActivity() {
    private var screenActive by mutableStateOf(false)
    override fun onStart() { super.onStart(); screenActive = true; PlayerService.visible = true }
    override fun onStop() { screenActive = false; PlayerService.visible = false; super.onStop() }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge(
            SystemBarStyle.dark(android.graphics.Color.BLACK),
            SystemBarStyle.dark(android.graphics.Color.BLACK)
        )
        val prefs = getSharedPreferences("controls", MODE_PRIVATE)
        Controls.mode = prefs.getInt("mode020", AUTO).coerceIn(0, AUTO)
        Controls.volume = prefs.getInt("volume", 90)
        if (Build.VERSION.SDK_INT >= 33 && !prefs.getBoolean("asked", false)) {
            prefs.edit { putBoolean("asked", true) }
            requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 1)
        }
        setContent {
            MaterialTheme(colorScheme = Mono) {
                Surface(Modifier.fillMaxSize(), color = Ink) {
                    if (screenActive) Dashboard()
                }
            }
        }
    }
}

@Composable
private fun Dashboard() {
    val context = LocalContext.current
    val prefs = remember { context.getSharedPreferences("controls", Context.MODE_PRIVATE) }
    val link by Controls.state.collectAsState()
    val service = remember(context) { Intent(context, PlayerService::class.java) }
    var volume by remember { mutableIntStateOf(Controls.volume) }
    var mode by remember { mutableIntStateOf(Controls.mode) }
    var settings by remember { mutableStateOf(false) }
    var details by remember() { mutableStateOf(false) }
    val modes = listOf("Игры", "Видео", "Музыка", "Авто")
    val descriptions = listOf(
        "Быстрый отклик при стабильном Wi-Fi",
        "Плавное воспроизведение фильмов",
        "Увеличенный буфер для музыки",
        "Подстройка буфера от 25 до 65 мс по качеству сети"
    )
    var manual by remember { mutableStateOf(false) }
    var devices by remember { mutableStateOf(emptyList<JSONObject>()) }
    var selected by remember { mutableStateOf(prefs.getString("lastIp","")) }
    var searching by remember { mutableStateOf(true) }
    LaunchedEffect(link.active) {
        while (!link.active) {
            val result = withContext(Dispatchers.IO) { JSONArray(Native.search()) }
            devices = List(result.length()) { result.getJSONObject(it) }
            searching = false
            delay(2400)
        }
    }
    fun connect(peer: JSONObject) {
        selected = peer.getString("ip")
        prefs.edit { putString("lastIp",selected) }
        Controls.connect(context, peer)
    }
    val peer = devices.find { it.getString("ip") == selected } ?: devices.firstOrNull()
    val pairing = link.code.isNotEmpty()
    val title = when {
        link.active -> link.name.ifBlank { link.ip }
        peer != null -> peer.optString("name").ifBlank { peer.optString("ip") }
        searching -> "Ищем компьютер"
        else -> "Нет компьютера"
    }
    val status = when {
        pairing -> "Сопряжение"
        link.connected -> "В эфире"
        link.active -> "Подключение"
        searching -> "Поиск"
        peer != null -> "Доступен"
        else -> "Нет связи"
    }
    val hint = when {
        pairing -> "Сверьте код на компьютере"
        link.connected -> ""
        link.message.isNotBlank() -> link.message
        peer != null -> peer.optString("ip")
        else -> "Запустите AudioSwap на ПК в той же сети Wi-Fi"
    }
    BoxWithConstraints(Modifier.fillMaxSize().safeDrawingPadding().imePadding(),
        contentAlignment = Alignment.TopCenter) {
        val space = ((maxHeight - 560.dp) / 3).coerceIn(18.dp, 88.dp)
        Column(Modifier.widthIn(max = 510.dp).fillMaxWidth().verticalScroll(rememberScrollState())
            .padding(horizontal = 24.dp, vertical = 20.dp),
            horizontalAlignment = Alignment.CenterHorizontally) {
            Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                Image(painterResource(R.drawable.mark), null, Modifier.size(32.dp))
                Text("AudioSwap", Modifier.padding(start = 9.dp).weight(1f), fontSize = 21.sp,
                    fontWeight = FontWeight.SemiBold, letterSpacing = (-.6).sp,
                    maxLines = 1, overflow = TextOverflow.Ellipsis)
                Box(Modifier.size(7.dp).background(if (link.connected) White else Dim,
                    RoundedCornerShape(50)))
                Crossfade(status, animationSpec = tween(180), label = "Статус") {
                    Text(it, Modifier.padding(start = 7.dp), fontSize = 13.sp,
                        color = if (link.connected) White else Dim)
                }
            }
            Spacer(Modifier.height(space))
            Column(Modifier.fillMaxWidth().animateContentSize(tween(190)),
                horizontalAlignment = Alignment.CenterHorizontally) {
                Text(if (pairing) "ПЕРВОЕ ПОДКЛЮЧЕНИЕ" else "ИСТОЧНИК ЗВУКА",
                    color = Dim, fontSize = 11.sp, fontWeight = FontWeight.Medium, letterSpacing = 1.8.sp)
                Text(title, Modifier.padding(top = 9.dp), fontSize = 31.sp, lineHeight = 36.sp,
                    textAlign = TextAlign.Center, fontWeight = FontWeight.SemiBold,
                    letterSpacing = (-.8).sp, maxLines = 2, overflow = TextOverflow.Ellipsis)
                if (hint.isNotEmpty()) Text(hint, Modifier.padding(top = 9.dp), color = Dim,
                    textAlign = TextAlign.Center, fontSize = 14.sp, lineHeight = 20.sp)
                if (pairing) {
                    Text(link.code.chunked(3).joinToString(" "), Modifier.padding(vertical = 22.dp),
                        fontSize = 36.sp, fontWeight = FontWeight.Bold, letterSpacing = 2.sp,
                        textAlign = TextAlign.Center)
                } else {
                    Wave(link.peak, link.connected)
                }
            }
            if (!link.active && devices.size > 1) {
                devices.forEach { item ->
                    Row(Modifier.fillMaxWidth().clip(Rounded).clickable { selected = item.getString("ip") }
                        .heightIn(min = 50.dp).padding(horizontal = 10.dp),
                        verticalAlignment = Alignment.CenterVertically) {
                        RadioButton(selected = item == peer, onClick = null)
                        Text(item.getString("name"), Modifier.padding(horizontal = 10.dp).weight(1f),
                            maxLines = 2, overflow = TextOverflow.Ellipsis)
                        Text(item.getString("ip"), color = Dim, fontSize = 13.sp)
                    }
                }
            }
            Spacer(Modifier.height(space / 2))
            Button(onClick = {
                if (link.active) context.stopService(service)
                else if (peer != null) connect(peer) else manual = true
            }, modifier = Modifier.fillMaxWidth().heightIn(min = 56.dp),
                shape = RoundedCornerShape(18.dp),
                colors = ButtonDefaults.buttonColors(containerColor = White, contentColor = Ink)) {
                if (link.active || peer != null) {
                    Glyph(Symbol.Power, Ink)
                    Spacer(Modifier.width(10.dp))
                }
                Text(when {
                    link.active && !link.connected -> "Отменить"
                    link.active -> "Отключить"
                    peer == null -> "Ввести IP компьютера"
                    else -> "Подключить"
                }, fontWeight = FontWeight.SemiBold, fontSize = 17.sp)
            }
            if (!link.active && peer != null) {
                TextButton(onClick = { manual = true }) { Text("Подключиться по IP", color = Dim) }
            }
            Spacer(Modifier.height(if (link.active) 24.dp else 8.dp))
            Column(Modifier.fillMaxWidth().background(SurfaceBlack, Rounded)
                .padding(horizontal = 20.dp, vertical = 6.dp)) {
                Row(Modifier.fillMaxWidth().padding(top = 14.dp), verticalAlignment = Alignment.CenterVertically) {
                    Glyph(Symbol.Speaker, White)
                    Text("Громкость", Modifier.padding(start = 12.dp).weight(1f), fontSize = 16.sp)
                    Text("$volume %", color = Dim, fontSize = 15.sp)
                }
                Slider(volume.toFloat(), onValueChange = {
                    volume = it.roundToInt()
                    Controls.volume = volume
                }, modifier = Modifier.semantics { contentDescription = "Громкость" },
                    valueRange = 0f..100f,
                    colors = SliderDefaults.colors(thumbColor = White, activeTrackColor = White,
                        inactiveTrackColor = Divider),
                    onValueChangeFinished = { prefs.edit { putInt("volume", volume) } })
                HorizontalDivider(color = Divider)
                MenuRow(Symbol.Mode, "Режим", modes[mode]) { settings = true }
                HorizontalDivider(color = Divider)
                MenuRow(Symbol.Chart, "Диагностика", "") { details = true }
            }
        }
    }
    if (details) {
        AlertDialog(onDismissRequest = { details = false }, containerColor = SurfaceBlack,
            title = { Text("Диагностика") },
            text = {
                Column(Modifier.verticalScroll(rememberScrollState())) {
                    JournalActions()
                    if (link.connected) {
                        HorizontalDivider(Modifier.padding(vertical = 14.dp), color = Divider)
                        val missing = link.lost + link.recovered
                        val percent = 100.0 / max(1L, link.received + missing)
                        val transport = if (link.diagnostics?.reliable == true) "TCP" else "UDP"
                        Text("${link.ip}  ·  $transport  ·  Стерео 48 кГц", color = Dim)
                        DiagnosticRow("Пинг", "${link.rtt} мс")
                        DiagnosticRow("Буфер", "${link.buffer} мс")
                        DiagnosticRow("Потери до", "%.3f %%".format(missing * percent))
                        DiagnosticRow("После восстановления", "%.3f %%".format(link.lost * percent))
                        link.diagnostics?.let { d ->
                            HorizontalDivider(Modifier.padding(top = 16.dp), color = Divider)
                            DiagnosticRow("Колебания сети", "${d.jitter} мс")
                            DiagnosticRow("Восстановлено FEC", (link.recovered - d.afterRequest).toString())
                            DiagnosticRow("После запроса", if (d.retry) d.afterRequest.toString() else "Выкл.")
                            DiagnosticRow("Осталось пропусков", link.lost.toString())
                            DiagnosticRow("Переполнения очереди", d.overflows.toString())
                            DiagnosticRow("Опустошения очереди", d.underruns.toString())
                            DiagnosticRow("Сбои вывода Android", d.xruns.toString())
                            if (!d.retry) Text("Для повторных запросов обновите AudioSwap на ПК.",
                                fontSize = 13.sp, color = Dim, modifier = Modifier.padding(top = 12.dp))
                        }
                        Text("Для проверки задержки запустите «Тест синхронизации» на ПК. Bluetooth может добавлять задержку.",
                            Modifier.padding(top = 16.dp), fontSize = 13.sp, color = Dim, lineHeight = 18.sp)
                    }
                }
            }, confirmButton = { TextButton(onClick = { details = false }) { Text("Закрыть") } })
    }
    if (settings) {
        AlertDialog(containerColor = SurfaceBlack, onDismissRequest = { settings = false },
            title = { Text("Режим передачи") },
            text = {
                Column(Modifier.verticalScroll(rememberScrollState())) {
                    listOf(AUTO, 0, 1, 2).forEach { id ->
                        Row(Modifier.fillMaxWidth().clickable {
                            mode = id
                            Controls.mode = id
                            prefs.edit { putInt("mode020", id) }
                            settings = false
                        }.padding(vertical = 10.dp), verticalAlignment = Alignment.CenterVertically) {
                            RadioButton(selected = mode == id, onClick = null)
                            Column(Modifier.padding(start = 14.dp)) {
                                Text(modes[id], color = if (mode == id) White else Dim,
                                    fontSize = 16.sp, fontWeight = FontWeight.SemiBold)
                                Text(descriptions[id], color = Dim, fontSize = 13.sp, lineHeight = 18.sp)
                            }
                        }
                    }
                }
            },
            confirmButton = { TextButton(onClick = { settings = false }) { Text("Закрыть") } })
    }
    if (manual) {
        var ip by remember { mutableStateOf(selected.orEmpty()) }
        val valid=ip.split(".").let { parts -> parts.size==4 && parts.all{it.toIntOrNull() in 0..255} }
        AlertDialog(containerColor = SurfaceBlack, onDismissRequest={manual=false}, title={Text("Адрес компьютера")},text={
            Column {
                Text("IP указан внизу окна AudioSwap на ПК.",color=Dim)
                OutlinedTextField(ip,{ip=it.filter { c -> c.isDigit() || c=='.' }.take(15)},
                    label={Text("IPv4")},singleLine=true,keyboardOptions=KeyboardOptions(keyboardType=KeyboardType.Ascii))
            }
        },confirmButton={TextButton(enabled=valid,onClick={
            manual=false
            connect(JSONObject().put("ip",ip).put("name","").put("fingerprint",""))
        }){Text("Подключить")}},dismissButton={TextButton(onClick={manual=false}){Text("Отмена")}})
    }
}

@Composable private fun DiagnosticRow(label: String, value: String) {
    Row(Modifier.fillMaxWidth().padding(top = 10.dp), verticalAlignment = Alignment.CenterVertically) {
        Text(label, Modifier.weight(1f).padding(end = 8.dp), color = Dim, fontSize = 13.sp)
        Text(value, color = White, fontSize = 14.sp, fontWeight = FontWeight.SemiBold)
    }
}

private enum class Symbol { Speaker, Mode, Power, Chart, Arrow }

@Composable private fun MenuRow(symbol: Symbol, label: String, value: String, click: () -> Unit) {
    Row(Modifier.fillMaxWidth().clickable(onClick = click).heightIn(min = 58.dp),
        verticalAlignment = Alignment.CenterVertically) {
        Glyph(symbol, White)
        Text(label, Modifier.padding(horizontal = 12.dp).weight(1f), fontSize = 16.sp)
        if (value.isNotEmpty()) Text(value, color = Dim, fontSize = 15.sp)
        Glyph(Symbol.Arrow, Dim)
    }
}

@Composable private fun Glyph(symbol: Symbol, color: Color) {
    Canvas(Modifier.size(21.dp)) {
        val u = size.width / 24f
        val w = 1.9f * u
        fun line(x: Int, y: Int, x2: Int, y2: Int) =
            drawLine(color, Offset(u*x,u*y), Offset(u*x2,u*y2), w, StrokeCap.Round)
        fun arc(x: Int, y: Int, d: Int, start: Float, sweep: Float) = drawArc(color, start, sweep,
            false, Offset(u*x,u*y), Size(u*d,u*d), style = Stroke(w,cap = StrokeCap.Round))
        when (symbol) {
            Symbol.Power -> { line(12,2,12,11); arc(3,4,18,-55f,290f) }
            Symbol.Speaker -> {
                line(2,9,6,9); line(6,9,11,5); line(11,5,11,19); line(11,19,6,15)
                line(6,15,2,15); line(2,15,2,9); arc(8,7,10,-43f,86f); arc(4,3,18,-43f,86f)
            }
            Symbol.Chart -> { line(4,18,4,14); line(9,18,9,11); line(14,18,14,7); line(19,18,19,3) }
            Symbol.Mode -> {
                line(3,7,6,7); line(12,7,21,7); line(3,17,12,17); line(18,17,21,17)
                arc(6,4,6,0f,360f); arc(12,14,6,0f,360f)
            }
            Symbol.Arrow -> { line(12,7,17,12); line(17,12,12,17) }
        }
    }
}

@Composable private fun Wave(peak: Int, active: Boolean) {
    val history = remember(active) { mutableStateListOf<Float>().apply { repeat(48) { add(0f) } } }
    val current by rememberUpdatedState(peak)
    LaunchedEffect(active) {
        while (active) {
            history.removeAt(0)
            history.add(sqrt(current.coerceIn(0,32768)/32768f))
            delay(75)
        }
    }
    Canvas(Modifier.padding(top = 22.dp).widthIn(max = 300.dp).fillMaxWidth().height(64.dp)) {
        val step = size.width / history.size
        history.forEachIndexed { index, value ->
            val t = (index + .5f) / history.size
            val h = value * size.height * .44f
            val opacity = (.3f + .7f * sin(t*PI.toFloat())) * if (active) 1f else .38f
            drawLine(White.copy(alpha = opacity), Offset(t*size.width, center.y-h),
                Offset(t*size.width, center.y+h+.1f), step*.5f, StrokeCap.Round)
        }
    }
}

private enum class JournalAction(val code: Int) {
    Mark(1), Export(2), Clear(3)
}

@Composable
private fun JournalActions() {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    var busy by remember { mutableStateOf(false) }
    var confirm by remember { mutableStateOf(false) }
    fun run(action: JournalAction) {
        if (busy) return
        busy = true
        scope.launch {
            try {
                val report = withContext(Dispatchers.IO) {
                    val cache = File(context.cacheDir, "reports")
                    if (action == JournalAction.Export) check(cache.isDirectory || cache.mkdirs())
                    if (action != JournalAction.Mark) {
                        cache.listFiles()?.filter { it.isFile }?.forEach { check(it.delete()) }
                    }
                    val name = checkNotNull(Native.report(context.noBackupFilesDir.absolutePath,
                        Build.VERSION.SDK_INT, action.code, cache.absolutePath))
                    if (action == JournalAction.Export) {
                        FileProvider.getUriForFile(context, context.packageName + ".reports", File(cache, name))
                    } else null
                }
                if (report != null) {
                    val intent = Intent(Intent.ACTION_SEND).apply {
                        type = "application/zip"
                        putExtra(Intent.EXTRA_STREAM, report)
                        clipData = ClipData.newRawUri("AudioSwap", report)
                        addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                    }
                    context.startActivity(Intent.createChooser(intent, "Экспортировать отчёт"))
                } else {
                    val message = if (action == JournalAction.Mark) "Проблема отмечена" else "Журнал очищен"
                    Toast.makeText(context, message, Toast.LENGTH_SHORT).show()
                }
            } catch (e: CancellationException) {
                throw e
            } catch (_: Exception) {
                Toast.makeText(context, "Действие не выполнено. Проверьте свободное место и повторите.",
                    Toast.LENGTH_LONG).show()
            } finally {
                busy = false
            }
        }
    }
    Text("Последние 30 минут работы. Без записи звука. Отчёт остаётся на устройстве, пока вы не поделитесь им.",
        color = Dim, fontSize = 13.sp, lineHeight = 18.sp)
    Button(onClick = { run(JournalAction.Mark) }, enabled = !busy,
        modifier = Modifier.fillMaxWidth().padding(top = 12.dp)) { Text("Отметить проблему") }
    OutlinedButton(onClick = { run(JournalAction.Export) }, enabled = !busy,
        modifier = Modifier.fillMaxWidth()) { Text("Экспортировать отчёт") }
    TextButton(onClick = { confirm = true }, enabled = !busy,
        modifier = Modifier.fillMaxWidth()) { Text("Очистить журнал", color = Dim) }
    if (confirm) {
        AlertDialog(containerColor = SurfaceBlack, onDismissRequest = { confirm = false },
            title = { Text("Очистить журнал?") },
            text = { Text("Записи на телефоне будут удалены. Журнал на ПК сохранится.") },
            confirmButton = { TextButton(onClick = { confirm = false; run(JournalAction.Clear) }) { Text("Очистить") } },
            dismissButton = { TextButton(onClick = { confirm = false }) { Text("Отмена") } })
    }
}
