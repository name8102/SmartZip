//! Reproducible synthetic filenames; no user archives or external corpora.
//! Score exact decoded names (not encoding aliases) and confident mistakes.
//! The grouped cases and baseline method are documented in docs/name-encoding.md.
use encoding_rs::Encoding;
use smartzip_encoding::{Analysis, NameInput};

const SOURCES: &[(&str, &[&str])] = &[
    (
        "GB18030",
        &[
            "相册/夏天的海边.jpg",
            "账单明细.xlsx",
            "会議室/活动预告.pdf",
            "读我.txt",
            "源代码/工具箱.rs",
            "说明.md",
            "设计图终稿.psd",
            "安装包/版本更新.log",
            "中文.zip",
            "音乐/夜空下.flac",
            "公共资料/培训名单.docx",
            "地铁线路图.png",
        ],
    ),
    (
        "Big5",
        &[
            "相簿/九份風景.jpg",
            "收據明細.xlsx",
            "總務處/活動公告.pdf",
            "讀我.txt",
            "專案/測試腳本.rs",
            "說明.md",
            "簡報最終版.pptx",
            "安裝程式/更新紀錄.log",
            "國語.zip",
            "聲音/月光曲.flac",
            "學習資料/培訓名單.docx",
            "車站地圖.png",
        ],
    ),
    (
        "Shift_JIS",
        &[
            "旅行/夏の海.jpg",
            "売上一覧.xlsx",
            "図書室/お知らせ.pdf",
            "はじめに.txt",
            "開発/環境設定.rs",
            "付録.md",
            "企画書最終版.pptx",
            "インストール/更新履歴.log",
            "東京.zip",
            "音楽/夜明け.flac",
            "配布資料/参加者名簿.docx",
            "地下鉄路線図.png",
        ],
    ),
    (
        "EUC-JP",
        &[
            "日記/港の風景.jpg",
            "利用明細.xlsx",
            "会議室/予定表.pdf",
            "使い方.txt",
            "管理/処理手順.rs",
            "目次.md",
            "見積書控え.pdf",
            "ソフトウェア/変更点.log",
            "大阪.zip",
            "録音/青空.flac",
            "連絡先/緊急連絡網.docx",
            "案内地図.png",
        ],
    ),
    (
        "EUC-KR",
        &[
            "여행/바닷가.jpg",
            "주문내역.xlsx",
            "도서관/공지사항.pdf",
            "읽어주세요.txt",
            "프로젝트/설정.rs",
            "부록.md",
            "최종보고서.pptx",
            "프로그램/업데이트.log",
            "서울.zip",
            "음악/아침.flac",
            "자료실/참가자명단.docx",
            "지하철노선도.png",
        ],
    ),
    (
        "windows-1252",
        &[
            "été/plage.jpg",
            "coût.xlsx",
            "réunion/événement.pdf",
            "à lire.txt",
            "source/paramètres.rs",
            "résumé.md",
            "présentation finale.pptx",
            "données/historique.log",
            "café.zip",
            "musique/forêt.flac",
            "école/élèves.docx",
            "itinéraire.png",
        ],
    ),
    (
        "UTF-8",
        &[
            "相簿/春の海.jpg",
            "费用清单.xlsx",
            "회의/通知.pdf",
            "必读.txt",
            "工程/設定.rs",
            "目录.md",
            " Präsentation.pptx",
            "資料/履歴.log",
            "London📁.zip",
            "Música/夜.flac",
            "Résumé/名单.docx",
            "地図🗺.png",
        ],
    ),
];

#[derive(Clone)]
struct Entry {
    bytes: Vec<u8>,
    expected: &'static str,
}
fn encode(label: &str, expected: &'static str) -> Entry {
    let (bytes, _, errors) = Encoding::for_label(label.as_bytes())
        .unwrap()
        .encode(expected);
    assert!(!errors, "{label}: {expected}");
    Entry {
        bytes: bytes.into_owned(),
        expected,
    }
}
fn predictions(input: &[Entry]) -> Vec<(Option<String>, f32)> {
    let detected = Analysis::paths(input.iter().map(|e| NameInput {
        raw: &e.bytes,
        native: None,
    }));
    input
        .iter()
        .zip(&detected.decisions)
        .enumerate()
        .map(|(i, (e, d))| {
            (
                detected.decode(
                    i,
                    NameInput {
                        raw: &e.bytes,
                        native: None,
                    },
                ),
                d.confidence,
            )
        })
        .collect()
}
fn score(
    label: &str,
    archives: &[Vec<Entry>],
    min_correct: usize,
    min_full: usize,
    max_wrong: usize,
) {
    let (mut count, mut correct, mut wrong70, mut wrong90, mut full) = (0, 0, 0, 0, 0);
    for input in archives {
        let mut all = true;
        let out = predictions(input);
        assert_eq!(out.len(), input.len());
        for (entry, (guess, confidence)) in input.iter().zip(out) {
            count += 1;
            if guess.as_deref() == Some(entry.expected) {
                correct += 1;
                continue;
            }
            if std::env::var_os("DETAIL").is_some() {
                eprintln!("{label} {} -> {:?} {confidence:.2}", entry.expected, guess);
            }
            all = false;
            if confidence >= 0.7 {
                wrong70 += 1
            }
            if confidence >= 0.9 {
                wrong90 += 1
            }
        }
        if all {
            full += 1
        }
    }
    println!("{label:15} exact={correct}/{count}, wrong>=70={wrong70}, wrong>=90={wrong90}, full={full}/{}",archives.len());
    assert!(
        correct >= min_correct && full >= min_full && wrong70 <= max_wrong,
        "{label}"
    );
}

#[test]
fn regression_limits() {
    main();
}
fn main() {
    let rows: Vec<Vec<Entry>> = SOURCES
        .iter()
        .map(|(label, names)| names.iter().map(|s| encode(label, s)).collect())
        .collect();
    score("uniform", &rows, 84, 7, 0);
    let singles: Vec<_> = rows.iter().flatten().map(|e| vec![e.clone()]).collect();
    score("single", &singles, 81, 81, 0);
    let mixed: Vec<_> = (0..12)
        .map(|i| rows.iter().map(|row| row[i].clone()).collect())
        .collect();
    score("mixed", &mixed, 81, 9, 0);
    let one_off: Vec<_> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let mut v = row.clone();
            v.push(rows[(i + 1) % rows.len()][3].clone());
            v
        })
        .collect();
    score("one-off", &one_off, 90, 6, 0);
    let check: Vec<Vec<Entry>> = CHECK
        .iter()
        .map(|(label, names)| names.iter().map(|s| encode(label, s)).collect())
        .collect();
    score("check-uniform", &check, 56, 7, 0);
    let check_mixed: Vec<_> = (0..8)
        .map(|i| check.iter().map(|row| row[i].clone()).collect())
        .collect();
    score("check-mixed", &check_mixed, 52, 6, 0);
    for (label, groups, floor) in [("titles", TITLES, 107), ("fields", FIELDS, 81)] {
        let rows: Vec<_> = groups
            .iter()
            .flat_map(|&(codec, names)| {
                names
                    .split_whitespace()
                    .map(move |name| vec![encode(codec, name)])
            })
            .collect();
        score(label, &rows, floor, floor, 1);
    }
}

// A second regression set for small names and extension-byte ambiguity. Include
// short labels, punctuation, kana, multi-level paths and code-page extensions.
const CHECK: &[(&str, &[&str])] = &[
    (
        "GB18030",
        &[
            "备忘/签收回执.pdf",
            "软件下载/注册码说明.txt",
            "乐谱.png",
            "序号_003/好久不见.mp3",
            "图例（修订）.svg",
            "午餐.csv",
            "课程表.xlsx",
            "我的收藏/春江花月夜.m4a",
        ],
    ),
    (
        "Big5",
        &[
            "表單/辦理進度.pdf",
            "連結/常見問題.txt",
            "圖鑑.png",
            "第003集/往事如煙.mp3",
            "網頁（舊）.svg",
            "早安.csv",
            "財務表.xlsx",
            "錄音備份/晚安曲.m4a",
        ],
    ),
    (
        "Shift_JIS",
        &[
            "記録/申込書.pdf",
            "圧縮/サンプルデータ.txt",
            "一覧.png",
            "第003回/雨あがり.mp3",
            "背景（仮）.svg",
            "食事.csv",
            "予定表.xlsx",
            "お気に入り/遠い空.m4a",
        ],
    ),
    (
        "EUC-JP",
        &[
            "窓口/領収書.pdf",
            "資料/ご利用の前に.txt",
            "商品.png",
            "第003話/虹の向こう.mp3",
            "風景（秋）.svg",
            "記録.csv",
            "会計簿.xlsx",
            "懐かしい歌/新しい季節.m4a",
        ],
    ),
    (
        "EUC-KR",
        &[
            "문서함/신청서.pdf",
            "도움말/시작하기.txt",
            "사진.png",
            "세번째/봄바람.mp3",
            "그림(임시).svg",
            "메뉴.csv",
            "회의록.xlsx",
            "보관함/우리들의 노래.m4a",
        ],
    ),
    (
        "windows-1252",
        &[
            "München/öffnungszeiten.pdf",
            "aide/aperçu.txt",
            "fiancé.png",
            "pièce 003/été.mp3",
            "grüße.svg",
            "café.csv",
            "dépôt.xlsx",
            "áudio/canção.m4a",
        ],
    ),
    (
        "UTF-8",
        &[
            "附件/🦊.pdf",
            "文書/안녕하세요.txt",
            "美食.png",
            "003/Réveil.mp3",
            "風景.svg",
            "午后.csv",
            "résultats.xlsx",
            "Album／写真/春の雪.m4a",
        ],
    ),
];

// Independent short-field sources, with and without name extensions.
const TITLES: &[(&str, &str)] = &[
    ("GB18030", "目录 图片 小说 封面 字幕 资源 角色 人物 初始 特典 配音 剧情 音频 补丁 图集 字体 游戏 攻略 字典 美术"),
    ("Big5", "目錄 圖片 小說 封面 字幕 資源 角色 人物 初始 特典 配音 劇情 音訊 補丁 圖集 字體 遊戲 攻略 字典 美術"),
    ("Shift_JIS", "背景 画像 特典 音声 原画 台本 立絵 本体 登場 人物 作品 設定 資料 修正 読本 演出 壁紙 音源 動画 素材"),
    ("EUC-JP", "背景 画像 特典 音声 原画 台本 立絵 本体 登場 人物 作品 設定 資料 修正 読本 演出 壁紙 音源 動画 素材"),
    ("EUC-KR", "게임 사진 음성 설정 일러스트 동영상 파일 실행 배경 음악 자료 책 표지 작품 수정 번역 한글 패치 자막 만화"),
    ("UTF-8", "背景 素材 目录 图片 ½ 日本語 파일 음악 résumé café"),
    ("windows-1252", "été musée café côté façon façade père Noël élève coût"),
    ("windows-1251", "фото книга текст музыка образ игра урок архив файл папка"),
];
const FIELDS: &[(&str, &str)] = &[
    (
        "GB18030",
        "夜航 山间来信 冬日小镇 片尾曲 隐藏关卡 配置文件 剧院 文件夹 资料集 归途 北站 章节",
    ),
    (
        "Big5",
        "夜航 山間來信 冬日小鎮 片尾曲 隱藏關卡 配置檔案 劇院 資料夾 資料集 歸途 北站 章節",
    ),
    (
        "Shift_JIS",
        "光 星の旅人 案内書 冒険日誌 起動用 白昼夢 語り手 登録 曲名 設計図 追憶 終章",
    ),
    (
        "EUC-JP",
        "夏 少女の記憶 古い町 港町 写真集 補足説明 夜明け 操作方法 旅路 誕生日 付属品 朗読",
    ),
    (
        "EUC-KR",
        "별 기차역 이야기 여행자 마지막 음악회 이름표 노래책 제목 밤하늘 초대장 사진첩",
    ),
    (
        "UTF-8",
        "Ångström ½ Straße àçai 海図 オト 雨天 追光 회의실 Добрый café-01 風と空",
    ),
    (
        "windows-1251",
        "библиотека песня новый сюжет окно архивы голос город кино музыка-2 берег юг",
    ),
    (
        "windows-1252",
        "élégie Rêve rôle forêt-12 garçon schön Frühling Noël-02 île succès cœur étude",
    ),
];
