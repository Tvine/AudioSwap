#!/usr/bin/env bash
# Regenerate only when windows/logo.svg changes. Normal builds use committed icons.
set -eu
cd "$(dirname "$0")/.."
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
svg=windows/logo.svg
res=android/app/src/main/res
mkdir -p "$res/drawable" "$res/mipmap-anydpi"
# Keep the counter open in the 16–24 px notification/tray variants.
sed -e 's/37L44 57L51 78L58 62L64 67/38L51 78L64 67/' -e 's/stroke-width="6"/stroke-width="10"/' "$svg" > "$tmp/small.svg"
inkscape "$svg" -w 512 -o "$tmp/large.png"
inkscape "$tmp/small.svg" -w 512 -o "$tmp/small.png"
sizes=()
for size in 256 128 64 48 40 32 24 20 16; do
    variant=large
    if [ "$size" -le 24 ]; then variant=small; fi
    magick "$tmp/$variant.png" -resize "${size}x$size" -depth 8 "PNG32:$tmp/$size.png"
    sizes+=("$tmp/$size.png")
done
magick "${sizes[@]}" windows/AudioSwap.ico

write_vector() {
    local file=$1 source=$2 width=$3 view=$4 scale=$5 offset=$6
    local body line weight
    body=$(sed -n 's/^ *<path fill="#FFFFFF" d="\([^"]*\)".*/\1/p' "$source")
    line=$(sed -n 's/^ *<path fill="none".* d="\([^"]*\)".*/\1/p' "$source")
    weight=$(sed -n 's/^ *<path fill="none".* stroke-width="\([0-9]*\)".*/\1/p' "$source")
    test -n "$body" && test -n "$line" && test -n "$weight"
    cat > "$res/drawable/$file.xml" <<XML
<vector xmlns:android="http://schemas.android.com/apk/res/android"
    android:width="${width}dp" android:height="${width}dp"
    android:viewportWidth="$view" android:viewportHeight="$view">
    <group android:scaleX="$scale" android:scaleY="$scale"
        android:translateX="$offset" android:translateY="$offset">
        <path android:fillColor="#FFFFFF" android:pathData="$body"/>
        <path android:strokeColor="#FFFFFF" android:strokeWidth="$weight"
            android:strokeLineCap="round" android:strokeLineJoin="round"
            android:pathData="$line"/>
    </group>
</vector>
XML
}
write_vector mark "$svg" 36 100 1 0
write_vector wave "$tmp/small.svg" 24 100 1 0
write_vector logo "$svg" 108 108 0.56 26
cat > "$res/mipmap-anydpi/ic_launcher.xml" <<'XML'
<adaptive-icon xmlns:android="http://schemas.android.com/apk/res/android">
    <background android:drawable="@android:color/black"/>
    <foreground android:drawable="@drawable/logo"/>
    <monochrome android:drawable="@drawable/logo"/>
</adaptive-icon>
XML
