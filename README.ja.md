# rvcs クイックスタート

rvcs は Rust 製の小さなバージョン管理システムです。ファイルの内容から ID を計算し、同じ内容は一度だけ保存します。履歴はリポジトリ直下の `.rvcs/` に記録されます。[English README](README.md)

## インストール

Rust と Cargo が使える環境で、次のコマンドを実行します。

```sh
cargo install --locked --git https://github.com/nktkt/rvcs
rvcs --version
```

## 最初のコミット

新しく作る `rvcs-demo` で、メモを1件記録します。`add` で次のコミットに含める内容を選び、`diff --staged` でその差分を確認できます。

```sh
rvcs init rvcs-demo
cd rvcs-demo
printf '最初のメモ\n' > notes.txt
rvcs add notes.txt
rvcs diff --staged
rvcs commit -m "メモを追加"
rvcs log -n 1
```

## 作業ファイルを復元する

`notes.txt` の未ステージの編集を破棄するには、`rvcs diff` で差分を確認し、`rvcs restore notes.txt` を実行します。ステージされている内容が作業ファイルに書き戻されます。誤って消したファイルも、一度 `add` してあれば初回コミット前から復元できます。

`rvcs restore <paths>...` にディレクトリを指定すると、配下の追跡ファイルが対象になります。未追跡ファイルや削除をステージしたファイルを直接指定するとエラーになります。未解決の競合と対象範囲が重なる場合や、ファイル、ディレクトリ、シンボリックリンクが復元先をふさいでいる場合も同様です。

## ステージを取り消す

`rvcs restore --staged <paths>...` は、指定したファイルやディレクトリ配下のステージ内容を現在のコミットに戻します。作業中の編集は手元に残ります。初回コミット前に使うと、指定したファイルはステージから外れて未追跡になります。

たとえば編集中の `notes.txt` を誤ってステージしたら、`rvcs restore --staged notes.txt` で取り消します。`rvcs diff` で編集内容を確認し、準備ができたら `rvcs add notes.txt` で再びステージします。

## ブランチで編集する

`draft` ブランチでメモを追記し、`main` に戻って変更を取り込みます。

```sh
rvcs branch draft
rvcs checkout draft
printf '下書きで追記した行\n' >> notes.txt
rvcs diff
rvcs add notes.txt
rvcs commit -m "メモに追記"
rvcs checkout main
rvcs merge draft
rvcs status
```

マージで競合が起きたら、`rvcs status` で対象ファイルを確認します。残したい内容に編集し、各ファイルを `rvcs add` でステージします。たとえば `notes.txt` を解決したら `rvcs add notes.txt` を実行します。すべて解決したら `rvcs merge --continue` でマージを完了します。

マージの途中で解決内容を見直したいときは、`rvcs restore --staged notes.txt` でそのファイルを未解決に戻せます。手元のファイルを編集し、もう一度 `rvcs add notes.txt` で解決内容を登録します。

マージ全体を取り消すには `rvcs merge --abort` を実行します。ステージ済みの内容とマージ対象のファイルが、マージ開始前の状態に戻ります。
