fn main() {
    // Компилируем ресурсный скрипт: манифест (DPI + Common Controls v6) и иконку.
    // Работает только на этапе сборки, на портативность exe не влияет.
    embed_resource::compile("app.rc", embed_resource::NONE)
        .manifest_optional()
        .unwrap();
}
