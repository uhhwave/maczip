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

## 出力形式について

サイドカーは対象ファイルの直後に挿入されます（足りない `__MACOSX` のディレクトリエントリは、その直前に書かれます）。付くのは通常ファイルのうち、リソースフォークまたは拡張属性を持つものだけです。これは複数の実物ZIPで確認した挙動で、たとえば730エントリのアプリバンドルでは、拡張属性のある105ファイルにだけサイドカーが付いていました。全ファイルに付けたい場合は `--macosx-all` を使います。

各サイドカーは AppleDouble 形式（RFC 1740）で、FinderInfo（エントリID 9）とリソースフォーク（エントリID 2）を格納します。FinderInfoの末尾にある `ATTR` ブロックには拡張属性が入ります。シンボリックリンクは圧縮されず、拡張フィールドも付きません。

細部の形式も実物に揃えています。ヘッダにはUX拡張フィールド（ローカル側はアクセス日時・更新日時・uid・gidの12バイト、中央ディレクトリ側は日時だけの8バイト）を付け、圧縮エントリはデータディスクリプタ付きで書き、DOS日時はローカル時刻で記録します。`inspect` の表示も実物に合わせて、拡張属性（例: `com.apple.provenance`）まで読み取ります。

Windows上では実際のMacファイルが持つFinderInfoは読めないため、新規作成時のFinderInfoはゼロ埋めしたものを生成します。NTFSの代替データストリーム `:rsrc` が存在する場合はリソースフォークとして取り込み、その他の代替データストリームは拡張属性として取り込みます。展開時も同様に、リソースフォークと拡張属性を代替データストリームとして書き戻します。

`--deterministic` を付けると、すべてのエントリの日時を1980年1月1日に固定し、uid/gidも0にします。あわせてエントリの走査順もソートされるため、同じ入力からは常に同じハッシュのZIPが得られます（通常はOSの読み出し順で走査します）。

## 対応形式

- 入力: フォルダ、または単一ファイル
- ZIPの圧縮方式: Stored、Deflate
- AppleDouble: バージョン2（マジック `0x00051607`）の読み書き

