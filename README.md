# maczip

macOSでZIPを作ると、Finderのタグやコメント、リソースフォークといった「Mac固有の情報」は `__MACOSX` フォルダの中の `._` という名のサイドカーに格納されます。WindowsやLinuxでそのZIPを展開すると、このサイドカーがただのゴミファイルとして残ってしまうのは、多くの人が一度は見たことがあると思います。

maczip はその仕組みを再現するための小さなツールです。`__MACOSX` 付きのZIPを意図的に作ることもできますし、すでにあるZIPの中身を確認して、不要なサイドカーだけを取り除くこともできます。

## できること

- `create`: `__MACOSX/._` 形式のサイドカー付きZIPを作成します
- `inspect`: ZIPの中の通常ファイルとAppleDoubleサイドカーを対応づけて、FinderInfoやリソースフォークの有無を表示します
- `extract`: サイドカーを通常ファイルにマージして展開します（`--raw` を付けるとマージせず、サイドカーもそのまま書き出します）
- `clean`: ZIPから `__MACOSX` のサイドカーを取り除いた版を作ります
- `--deterministic`: 日時を固定して、同じ入力から常に同じバイト列のZIPを出力します

## ビルド

Rust が必要です（依存クレートは圧縮用の `flate2` のみですが、実際のmacOS製ZIPと同じ圧縮ストリームを得るためにC版のzlibを使います。そのためCコンパイラも必要です。初回ビルドは10秒前後です）。圧縮の既定レベルは、実物に合わせて9です。

```sh
cargo build --release
```

## 使い方

```sh
# フォルダを圧縮する（サイドカーは、拡張属性やリソースフォークのあるファイルにのみ付きます）
maczip create myfolder -o myfolder.zip

# 全ファイルにサイドカーを付ける場合
maczip create myfolder -o myfolder.zip --macosx-all

# テキストファイルの改行をLFに統一する（中身が変わります）／所有者を上書きする
maczip create myfolder -o myfolder.zip --lf --uid 501 --gid 20

# 圧縮なしや、決定的出力も選べます
maczip create myfolder -o myfolder.zip --store
maczip create myfolder -o myfolder.zip --deterministic

# 中身を確認する
maczip inspect myfolder.zip

# 展開する（デフォルトではサイドカーがマージされ、__MACOSX は残りません）
maczip extract myfolder.zip -d out

# ゴミとしてそのまま展開したい場合
maczip extract myfolder.zip -d out --raw

# __MACOSXを取り除いた配布用ZIPを作る
maczip clean myfolder.zip -o clean.zip
```

