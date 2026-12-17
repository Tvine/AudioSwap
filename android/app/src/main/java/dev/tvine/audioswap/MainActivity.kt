package dev.tvine.audioswap

import android.Manifest
import android.content.Context
import android.content.Intent
import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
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

private val Ink = Color(0xff0b1319)
private val CardColor = Color(0xff15222b)
private val Dim = Color(0xffa4bac6)
private val Mint = Color(0xff5cf1d3)
private val White = Color(0xfff2fafb)
private val Rounded = RoundedCornerShape(22.dp)

class MainActivity : ComponentActivity() {
    private var screenActive by mutableStateOf(false)
    override fun onStart() { super.onStart(); screenActive = true; PlayerService.visible = true }
    override fun onStop() { screenActive = false; PlayerService.visible = false; super.onStop() }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        val prefs = getSharedPreferences("controls", MODE_PRIVATE)
        Controls.mode = prefs.getInt("mode020", AUTO).coerceIn(0, AUTO)
        Controls.volume = prefs.getInt("volume", 90)
        if (Build.VERSION.SDK_INT >= 33 && !prefs.getBoolean("asked", false)) {
            prefs.edit { putBoolean("asked", true) }
            requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 1)
        }
        setContent {
            MaterialTheme(colorScheme = darkColorScheme(primary = Mint, onPrimary = Ink,
                background = Ink, surface = CardColor, onSurface = White, onBackground = White)) {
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
    var details by remember(link.connected) { mutableStateOf(false) }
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
    Column(Modifier.fillMaxSize().safeDrawingPadding().imePadding().verticalScroll(rememberScrollState())
        .padding(horizontal = 22.dp, vertical = 18.dp), verticalArrangement = Arrangement.spacedBy(17.dp)) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Canvas(Modifier.size(34.dp)) {
                listOf(.2f,.56f,1f,.68f,.27f).forEachIndexed { i, a ->
                    val x = size.width * (.1f + .2f*i)
                    val d = a * size.height * .44f
                    drawLine(Mint, Offset(x,center.y-d),Offset(x,center.y+d),3.7.dp.toPx(),StrokeCap.Round)
                }
            }
            Text("AudioSwap", Modifier.padding(start=12.dp).weight(1f),fontSize=25.sp,
                fontWeight=FontWeight.Bold,letterSpacing=(-.8).sp)
            Text(if (link.connected) "В эфире" else "Wi-Fi", color=Mint,fontSize=13.sp,
                modifier=Modifier.background(Mint.copy(alpha=.09f),Rounded).padding(13.dp,7.dp))
        }
        Column(Modifier.fillMaxWidth().background(
            Brush.linearGradient(listOf(Color(0xff19373c), CardColor)),Rounded).padding(21.dp)) {
            Text(if (link.code.isNotEmpty()) "ПЕРВОЕ ПОДКЛЮЧЕНИЕ" else "ИСТОЧНИК ЗВУКА",
                color=Mint, fontWeight=FontWeight.Bold, fontSize=11.sp,letterSpacing=1.6.sp)
            val title = if (link.active) link.name.ifBlank {link.ip}
                else peer?.optString("name") ?: if (searching) "Ищем компьютер…" else "Компьютер не найден"
            Text(title,Modifier.padding(top=10.dp),fontSize=23.sp, fontWeight=FontWeight.Bold,
                maxLines=1,overflow=TextOverflow.Ellipsis)
            val subtitle = when {
                link.active -> if (link.connected) "${link.ip}  ·  Стерео 48 кГц" else link.message
                link.message.isNotEmpty() -> link.message
                peer != null -> peer.getString("ip")
                else -> "Запустите AudioSwap на ПК в той же сети"
            }
            Text(subtitle,Modifier.padding(top=4.dp),fontSize=14.sp,color=Dim)
            if (link.code.isNotEmpty()) {
                Text(link.code.chunked(3).joinToString(" "), Modifier.padding(top=16.dp),
                    fontWeight=FontWeight.Bold,fontSize=39.sp,color=Mint,letterSpacing=4.sp)
            } else Wave(link.peak,link.connected)
            if (link.connected) {
                val missing = link.lost + link.recovered
                val perPacket = 100.0 / max(1L, link.received + missing)
                val residual = "%.3f %%".format(link.lost * perPacket)
                Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween) {
                    Metric("Пинг", "${link.rtt} мс")
                    Metric("Буфер", "${link.buffer} мс")
                    Metric("Потери", residual)
                }
                TextButton(onClick = { details = !details }, modifier = Modifier.fillMaxWidth()) {
                    Text(if (details) "Скрыть диагностику" else "Диагностика соединения")
                }
                if (details) {
                    val d = link.diagnostics
                    if (d != null) {
                        HorizontalDivider(color = Dim.copy(alpha = .2f))
                        DiagnosticRow("Колебания сети", "${d.jitter} мс")
                        DiagnosticRow("Потери до восстановления", "%.3f %%".format(missing * perPacket))
                        DiagnosticRow("Восстановлено XOR", (link.recovered - d.afterRequest).toString())
                        DiagnosticRow("После запроса", if (d.retry) d.afterRequest.toString() else "Выкл.")
                        DiagnosticRow("Осталось пропусков", link.lost.toString())
                        DiagnosticRow("Переполнения очереди", d.overflows.toString())
                        DiagnosticRow("Опустошения очереди", d.underruns.toString())
                        DiagnosticRow("Сбои вывода Android", d.xruns.toString())
                        if (!d.retry) Text("Для повторных запросов обновите AudioSwap на ПК до 0.2.0.",
                            fontSize = 13.sp, color = Dim, modifier = Modifier.padding(top = 12.dp))
                    }
                }
            }
        }
        if (!link.active && devices.size>1) {
            devices.forEach { item ->
                Row(Modifier.fillMaxWidth().clip(Rounded).clickable { selected = item.getString("ip") },
                    verticalAlignment=Alignment.CenterVertically) {
                    RadioButton(selected=item==peer,onClick={selected=item.getString("ip")})
                    Text(item.getString("name"),Modifier.weight(1f))
                    Text(item.getString("ip"),color=Dim)
                }
            }
        }
        Button(onClick={
            if (link.active) context.stopService(service)
            else if (peer!=null) connect(peer) else manual=true
        }, modifier=Modifier.fillMaxWidth().height(57.dp), shape=RoundedCornerShape(17.dp),
            colors=ButtonDefaults.buttonColors(containerColor=if(link.active) CardColor else Mint,
                contentColor=if(link.active) White else Ink)) {
            Text(when { link.active -> "Отключить"; peer==null -> "Ввести IP компьютера"; else -> "Подключить" },
                fontWeight=FontWeight.Bold,fontSize=17.sp)
        }
        if (!link.active && peer!=null) {
            TextButton(onClick={manual=true},modifier=Modifier.align(Alignment.CenterHorizontally)) {
                Text("Подключиться по IP")
            }
        }
        Column(Modifier.fillMaxWidth().background(CardColor,Rounded).padding(19.dp)) {
            Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                Text("Режим · ${modes[mode]}", Modifier.weight(1f), fontSize = 17.sp,
                    fontWeight = FontWeight.SemiBold)
                TextButton(onClick = { settings = true }) { Text("Настройки") }
            }
            Text(descriptions[mode], color = Dim, fontSize = 14.sp, lineHeight = 19.sp)
        }
        Column(Modifier.fillMaxWidth().background(CardColor,Rounded).padding(19.dp)) {
            Row(Modifier.fillMaxWidth(),horizontalArrangement=Arrangement.SpaceBetween) {
                Text("Громкость",fontSize=16.sp,fontWeight=FontWeight.SemiBold)
                Text("$volume %",color=Mint,fontSize=16.sp)
            }
            Slider(volume.toFloat(),onValueChange={volume=it.roundToInt();Controls.volume=volume},
                valueRange=0f..100f,onValueChangeFinished={prefs.edit { putInt("volume",volume) }})
        }
        Text("Для проверки задержки запустите «Тест синхронизации» на ПК. Bluetooth может добавлять задержку.",
            fontSize=13.sp,color=Dim,lineHeight=19.sp)
    }
    if (settings) {
        AlertDialog(onDismissRequest = { settings = false },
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
                                Text(modes[id], color = if (mode == id) Mint else White,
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
        AlertDialog(onDismissRequest={manual=false}, title={Text("Адрес компьютера")},text={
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

@Composable private fun Metric(label:String,value:String) {
    Column {
        Text(label,color=Dim,fontSize=12.sp)
        Text(value,fontWeight=FontWeight.SemiBold,fontSize=16.sp)
    }
}

@Composable private fun Wave(peak:Int,active:Boolean) {
    val history=remember(active){mutableStateListOf<Float>().apply{ repeat(46){add(0f)} }}
    val current by rememberUpdatedState(peak)
    LaunchedEffect(active) {
        while (active) {
            history.removeAt(0)
            history.add(sqrt(current/32768f))
            delay(75)
        }
    }
    Canvas(Modifier.fillMaxWidth().height(100.dp)) {
        history.forEachIndexed { i,a ->
            val x=(i+.5f)*size.width/history.size
            val h=if(active) max(.75.dp.toPx(),a*size.height*.39f)
                else (2f+abs(sin(i*.41f)*cos(i*.17f))*15f).dp.toPx()
            drawLine(if(active) Mint else Mint.copy(alpha=.35f),Offset(x,center.y-h),
                Offset(x,center.y+h),size.width/history.size*.56f,StrokeCap.Round)
        }
    }
}
