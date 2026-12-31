//! `--help` and argument errors in the chosen language. The English text lives in
//! [`crate::cli`]; this holds the Vietnamese and lays it over the same `clap::Command`, so
//! parsing does not change.

use clap::builder::Styles;
use clap::error::ErrorKind;
use clap::{Arg, ArgAction, Command, CommandFactory};

use crate::cli::Cli;
use crate::i18n::Lang;

/// The Vietnamese help, in the order of [`crate::cli`]. The key of a command is its path
/// (`config check`), the key of an argument adds its field name (`config publish proxy`); the
/// program itself, and so every global flag, is under `fpostctl`. A text of more than one
/// paragraph is also the long help.
const VIETNAMESE: &[(&str, &str)] = &[
    (
        "fpostctl",
        "Cài đặt và vận hành blog Featherpost bằng Docker Compose",
    ),
    (
        "fpostctl dir",
        "Thư mục cài đặt. Mặc định: $FPOSTCTL_DIR; nếu không đặt thì là /srv/featherpost khi \
         thư mục này đã có hoặc khi bạn là root, còn lại là ~/featherpost",
    ),
    ("fpostctl host", "Chạy lệnh trên một máy khác qua SSH"),
    (
        "fpostctl dry_run",
        "Chỉ cho xem sẽ thay đổi gì, không thay đổi gì cả",
    ),
    ("fpostctl json", "In kết quả ở dạng máy đọc được"),
    ("fpostctl yes", "Trả lời “có” cho mọi câu hỏi"),
    ("init", "Tạo thư mục cài đặt và khởi động blog"),
    (
        "init force",
        "Ghi đè file docker-compose.yml hoặc Caddyfile không phải do fpostctl viết; nếu lần \
         init trước bị dừng giữa chừng thì làm lại từ đầu mà không hỏi (các giá trị trong \
         `.env` được giữ nguyên)",
    ),
    (
        "init print_proxy_config",
        "In cấu hình cho reverse proxy rồi thoát",
    ),
    ("config", "Kiểm tra cấu hình"),
    ("config check", "Kiểm tra `.env` và file Compose"),
    (
        "config publish",
        "Xem hoặc đặt các địa chỉ mà ứng dụng mở thêm ngoài 127.0.0.1:3000, cho reverse proxy \
         đặt ở máy chủ khác (không dùng Caddy đi kèm)",
    ),
    (
        "config publish addresses",
        "Một hoặc nhiều IP:PORT, ví dụ 10.0.0.5:3000; danh sách này thay cho danh sách cũ. \
         Không nhập gì thì hiện danh sách",
    ),
    (
        "config publish none",
        "Chỉ mở trên 127.0.0.1:3000, và bỏ TRUSTED_PROXIES khỏi .env, trừ khi ứng dụng nằm \
         trên một Docker network dùng chung (mọi container trên đó vẫn truy cập được ứng dụng). \
         Nếu dùng cùng --proxy thì TRUSTED_PROXIES là địa chỉ đó (địa chỉ của container proxy \
         trên network đó)",
    ),
    (
        "config publish proxy",
        "Địa chỉ hoặc dải địa chỉ của reverse proxy mà máy chủ này nhìn thấy (10.0.0.2); được \
         ghi vào TRUSTED_PROXIES trong .env, để chỉ địa chỉ này được quyền khai địa chỉ của \
         người truy cập. Muốn nhiều địa chỉ thì lặp lại tùy chọn hoặc cách nhau bằng dấu phẩy",
    ),
    (
        "config publish allow_public",
        "Chấp nhận cả địa chỉ công khai (ở đó ứng dụng trả lời bằng HTTP không mã hóa: bắt buộc \
         phải dùng tường lửa để bảo vệ các địa chỉ này)",
    ),
    (
        "config portfolio",
        "Xem hoặc đặt tên miền riêng của portfolio. Chế độ split bắt buộc phải có; ở chế độ \
         single, nếu không đặt thì trang nằm ở /portfolio của blog",
    ),
    (
        "config portfolio domain",
        "Tên miền, ví dụ me.example.com. Không nhập thì hiện tên miền đang đặt",
    ),
    (
        "config portfolio none",
        "Gỡ tên miền: portfolio trở lại là /portfolio của blog, còn ở chế độ split thì không ai \
         mở được nó. Dữ liệu đã lưu không thay đổi",
    ),
    (
        "config language",
        "Xem hoặc đặt ngôn ngữ thông báo của fpostctl: vi (tiếng Việt) hoặc en (tiếng Anh)",
    ),
    (
        "config language lang",
        "Ngôn ngữ mới. Không nhập thì hiện ngôn ngữ đang dùng",
    ),
    (
        "change-host",
        "Đổi tên miền của blog, hoặc chuyển giữa một tên miền và ba tên miền. Không kèm tùy \
         chọn thì lệnh sẽ hỏi; địa chỉ nào không nhập thì giữ nguyên",
    ),
    (
        "change-host mode",
        "split: blog, trang admin và các trang HTML dùng ba tên miền; single: tất cả dùng một \
         tên miền",
    ),
    (
        "change-host public_host",
        "Tên miền của blog, ví dụ blog.example.com",
    ),
    (
        "change-host admin_host",
        "Tên miền của trang admin (chế độ split)",
    ),
    (
        "change-host pages_host",
        "Tên miền của các trang HTML (chế độ split)",
    ),
    (
        "change-host skip_dns_check",
        "Không đợi tên miền mới trỏ về máy này",
    ),
    (
        "change-host replace_caddyfile",
        "Vẫn làm tiếp khi việc đổi chế độ khiến những chỗ bạn đã sửa trong Caddyfile không còn \
         được dùng",
    ),
    (
        "change-host forget_redirects",
        "Ngừng chuyển hướng các địa chỉ cũ và quên chúng đi. Dùng một mình thì không thay đổi \
         gì khác",
    ),
    (
        "update",
        "Cập nhật blog lên phiên bản mới hơn (`upgrade` dành cho chính fpostctl)",
    ),
    (
        "update check",
        "Chỉ kiểm tra có bản cập nhật không (thoát với mã 10 nếu có)",
    ),
    ("update to", "Chuyển sang phiên bản này"),
    ("update channel", "Kênh phát hành muốn theo dõi"),
    ("update image", "Dùng image này thay cho image chính thức"),
    (
        "upgrade",
        "Thay fpostctl này bằng bản phát hành mới hơn (blog giữ nguyên)",
    ),
    (
        "upgrade check",
        "Chỉ kiểm tra có fpostctl mới hơn không (thoát với mã 10 nếu có)",
    ),
    (
        "upgrade channel",
        "Kênh phát hành muốn theo dõi. Mặc định: rc nếu đang dùng bản thử nghiệm (pre-release), \
         còn lại là stable",
    ),
    ("rollback", "Quay lại bản trước lần cập nhật gần nhất"),
    ("versions", "Liệt kê các phiên bản có thể cài"),
    ("status", "Xem tình trạng blog"),
    ("logs", "Xem log của blog"),
    ("logs follow", "Tiếp tục in các dòng mới"),
    ("logs errors", "Chỉ hiện lỗi"),
    (
        "logs since",
        "Chỉ hiện các dòng từ mốc thời gian này, ví dụ `1h`",
    ),
    ("logs caddy", "Xem log của proxy thay cho log của blog"),
    (
        "logs all",
        "Hiện toàn bộ log còn giữ, không chỉ 200 dòng cuối",
    ),
    ("start", "Khởi động blog"),
    ("stop", "Dừng blog"),
    (
        "restart",
        "Khởi động lại blog trong container mới, để các thay đổi trong .env có hiệu lực",
    ),
    (
        "run",
        "Chạy một lệnh của blog trong container, ví dụ `run -- create-admin`",
    ),
    ("run args", "Lệnh cần chạy và các tham số của nó"),
    ("snapshot", "Chép thư mục dữ liệu thành một bản sao lưu"),
    ("snapshots", "Liệt kê các bản sao lưu"),
    (
        "snapshots remove_aside",
        "Xóa các thư mục `<time>-before-restore` (nơi các lần khôi phục đã dời dữ liệu cũ vào); \
         lệnh sẽ hỏi lại trước khi xóa",
    ),
    (
        "restore",
        "Khôi phục từ bản sao lưu trên máy chủ, bản sao lưu ngoài máy chủ hoặc file zip xuất dữ \
         liệu",
    ),
    ("restore snapshot", "Bản sao lưu cần khôi phục"),
    ("restore file", "File zip xuất dữ liệu cần khôi phục"),
    ("restore from", "Nơi tải bản sao lưu về: drive hoặc s3"),
];

/// What clap's own `help` command says.
const HELP_COMMAND: &str = "Xem trợ giúp của lệnh này hoặc của các lệnh con";

/// The command line with its help in `lang`.
pub fn command(lang: Lang) -> Command {
    match lang {
        Lang::En => Cli::command(),
        Lang::Vi => translate(Cli::command()),
    }
}

/// The Vietnamese help laid over `command`.
fn translate(mut command: Command) -> Command {
    // Building adds clap's own flags and `help` command, so they can be translated too.
    command.build();
    translate_one(command, "fpostctl")
}

/// `command`, found at `path` in [`VIETNAMESE`], and everything below it.
fn translate_one(command: Command, path: &str) -> Command {
    let mut command = command.mut_args(|arg| translate_arg(arg, path));
    if let Some(text) = vietnamese(path) {
        let (short, long) = paragraphs(text);
        command = command.about(short).long_about(long);
    }
    for sub in command.get_subcommands_mut() {
        let name = sub.get_name().to_string();
        let taken = std::mem::take(sub);
        *sub = if name == "help" {
            // It holds a copy of its siblings, so what is below it has the same path.
            translate_one(taken, path)
                .about(HELP_COMMAND)
                .long_about(None::<&str>)
        } else if path == "fpostctl" {
            translate_one(taken, &name)
        } else {
            translate_one(taken, &format!("{path} {name}"))
        };
    }
    let template = template(&command);
    command.help_template(template)
}

fn translate_arg(arg: Arg, path: &str) -> Arg {
    match arg.get_action() {
        // clap gives `-h` a long form when `--help` shows more than it.
        ArgAction::Help if arg.get_long_help().is_some() => arg
            .help("Xem trợ giúp (xem thêm với '--help')")
            .long_help("Xem trợ giúp (xem bản tóm tắt với '-h')"),
        ArgAction::Help => arg.help("Xem trợ giúp"),
        ArgAction::Version => arg.help("Xem số phiên bản"),
        _ => {
            let owner = if arg.is_global_set() {
                "fpostctl"
            } else {
                path
            };
            match vietnamese(&format!("{owner} {}", arg.get_id())) {
                Some(text) => {
                    let (short, long) = paragraphs(text);
                    arg.help(short).long_help(long)
                }
                None => arg,
            }
        }
    }
}

fn vietnamese(key: &str) -> Option<&'static str> {
    VIETNAMESE
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, text)| *text)
}

/// The short and the long help of a text: its first paragraph, and all of it when there are
/// more.
fn paragraphs(text: &str) -> (&str, Option<&str>) {
    match text.split_once("\n\n") {
        Some((first, _)) => (first, Some(text)),
        None => (text, None),
    }
}

/// clap's default help layout with Vietnamese headings, which clap itself writes in English.
fn template(command: &Command) -> String {
    let styles = Styles::default();
    let (header, usage) = (styles.get_header(), styles.get_usage());
    let mut out =
        format!("{{before-help}}{{about-with-newline}}\n{usage}Cách dùng:{usage:#} {{usage}}");
    let shown = |positional| {
        command
            .get_arguments()
            .any(|a| !a.is_hide_set() && a.is_positional() == positional)
    };
    for (present, heading, tag) in [
        (command.has_subcommands(), "Lệnh", "subcommands"),
        (shown(true), "Tham số", "positionals"),
        (shown(false), "Tùy chọn", "options"),
    ] {
        if present {
            out.push_str(&format!("\n\n{header}{heading}:{header:#}\n{{{tag}}}"));
        }
    }
    out.push_str("{after-help}");
    out
}

/// The sentence that goes before clap's own error text; empty when nothing is added.
pub fn explain(lang: Lang, kind: ErrorKind) -> String {
    if lang == Lang::En {
        return String::new();
    }
    match kind {
        ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => "",
        ErrorKind::InvalidSubcommand => "Không có lệnh này.",
        ErrorKind::UnknownArgument => "Lệnh này không nhận tùy chọn hoặc tham số đó.",
        ErrorKind::MissingSubcommand | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => {
            "Lệnh chưa đủ, hãy nhập thêm lệnh con."
        }
        ErrorKind::MissingRequiredArgument | ErrorKind::TooFewValues | ErrorKind::NoEquals => {
            "Còn thiếu giá trị hoặc tham số."
        }
        // clap also reports a flag without its value as an invalid value.
        ErrorKind::InvalidValue | ErrorKind::ValueValidation => {
            "Thiếu giá trị hoặc giá trị không hợp lệ."
        }
        ErrorKind::ArgumentConflict => {
            "Có tùy chọn hoặc tham số không dùng cùng lúc được, hoặc bị nhập lặp lại."
        }
        _ => "Lệnh bạn nhập chưa đúng.",
    }
    .into()
}

#[cfg(test)]
mod tests {
    use clap::builder::StyledStr;
    use clap::{Arg, ArgAction, Command, FromArgMatches};

    use super::*;

    fn built(mut command: Command) -> Command {
        command.build();
        command
    }

    /// Whether there is no Vietnamese text, or only the English one.
    fn lacks(english: Option<&StyledStr>, vietnamese: Option<&StyledStr>) -> bool {
        vietnamese.is_none_or(|v| english.is_some_and(|e| e.to_string() == v.to_string()))
    }

    /// The names of the visible commands and arguments of `en` whose help `vi` leaves as it is.
    fn untranslated(en: &Command, vi: &Command, path: &str, out: &mut Vec<String>) {
        let commands = [
            (en.get_about(), vi.get_about(), "about"),
            (en.get_long_about(), vi.get_long_about(), "long_about"),
            (en.get_before_help(), vi.get_before_help(), "before_help"),
            (en.get_after_help(), vi.get_after_help(), "after_help"),
            (
                en.get_before_long_help(),
                vi.get_before_long_help(),
                "before_long_help",
            ),
            (
                en.get_after_long_help(),
                vi.get_after_long_help(),
                "after_long_help",
            ),
        ];
        for (english, other, field) in commands {
            // Every command has a line in the list, even one without English help.
            if (english.is_some() || field == "about") && lacks(english, other) {
                out.push(format!("{path}: {field}"));
            }
        }
        for arg in en.get_arguments().filter(|a| !a.is_hide_set()) {
            let other = vi
                .get_arguments()
                .find(|a| a.get_id() == arg.get_id())
                .unwrap();
            let name = format!("{path} {}", arg.get_id());
            if lacks(arg.get_help(), other.get_help()) {
                out.push(format!("{name}: help"));
            }
            let long = arg.get_long_help();
            if long.is_some() && lacks(long, other.get_long_help()) {
                out.push(format!("{name}: long_help"));
            }
        }
        for sub in en.get_subcommands().filter(|c| !c.is_hide_set()) {
            let other = vi.find_subcommand(sub.get_name()).unwrap();
            let path = format!("{path} {}", sub.get_name());
            untranslated(sub, other, &path, out);
        }
    }

    /// Every command below `command`, with its path.
    fn walk(command: &Command, path: Vec<String>, out: &mut Vec<Vec<String>>) {
        for sub in command.get_subcommands() {
            let mut path = path.clone();
            path.push(sub.get_name().into());
            walk(sub, path, out);
        }
        out.push(path);
    }

    /// `-h` and `--help` of the command at `path`.
    fn rendered(root: &Command, path: &[String]) -> (String, String) {
        let mut command = root.clone();
        for name in path {
            command = command.find_subcommand(name).unwrap().clone();
        }
        (
            command.render_help().to_string(),
            command.render_long_help().to_string(),
        )
    }

    #[test]
    fn every_command_and_flag_has_vietnamese_help() {
        let mut missing = Vec::new();
        untranslated(
            &built(Cli::command()),
            &built(command(Lang::Vi)),
            "fpostctl",
            &mut missing,
        );
        assert!(missing.is_empty(), "no Vietnamese for: {missing:#?}");
    }

    #[test]
    fn a_new_command_or_flag_without_vietnamese_is_named() {
        let new = || {
            Cli::command()
                .subcommand(Command::new("frobnicate").about("Frob"))
                .mut_subcommand("status", |c| {
                    c.arg(Arg::new("wide").long("wide").action(ArgAction::SetTrue))
                })
                // A second paragraph added to texts that have a one-paragraph translation.
                .mut_subcommand("stop", |c| c.long_about("Stop the server.\n\nMore."))
                .mut_subcommand("logs", |c| {
                    c.mut_arg("follow", |a| a.long_help("Keep printing.\n\nMore."))
                })
        };
        let mut missing = Vec::new();
        untranslated(
            &built(new()),
            &built(translate(new())),
            "fpostctl",
            &mut missing,
        );
        for name in [
            "fpostctl frobnicate: about",
            "fpostctl status wide: help",
            "fpostctl stop: long_about",
            "fpostctl logs follow: long_help",
        ] {
            assert!(missing.contains(&name.into()), "{name}: {missing:?}");
        }
    }

    #[test]
    fn english_help_is_unchanged() {
        let original = built(Cli::command());
        let english = built(command(Lang::En));
        let mut paths = Vec::new();
        walk(&original, Vec::new(), &mut paths);
        for path in paths {
            assert_eq!(
                rendered(&english, &path),
                rendered(&original, &path),
                "{path:?}"
            );
        }
    }

    #[test]
    fn no_english_heading_is_left_in_vietnamese_help() {
        let vietnamese = built(command(Lang::Vi));
        let mut paths = Vec::new();
        walk(&vietnamese, Vec::new(), &mut paths);
        for path in paths {
            let (short, long) = rendered(&vietnamese, &path);
            for text in [short, long] {
                for word in ["Usage:", "Commands:", "Options:", "Arguments:", "Print "] {
                    assert!(!text.contains(word), "{path:?}: {text}");
                }
            }
        }
    }

    #[test]
    fn the_help_command_keeps_its_own_line() {
        let vietnamese = built(command(Lang::Vi));
        let config = vietnamese.find_subcommand("config").unwrap();
        for owner in [&vietnamese, config] {
            let help = owner.find_subcommand("help").unwrap();
            assert_eq!(help.get_about().unwrap().to_string(), HELP_COMMAND);
        }
    }

    #[test]
    fn a_text_of_two_paragraphs_is_the_short_and_the_long_help() {
        assert_eq!(paragraphs("Một"), ("Một", None));
        assert_eq!(paragraphs("Một\n\nHai"), ("Một", Some("Một\n\nHai")));
    }

    #[test]
    fn the_language_does_not_change_parsing() {
        for args in [
            "status",
            "--dir /x --host me@h --json -y restart",
            "run -- create-admin --username a",
            "run create-admin -h",
            "config publish 10.0.0.5:3000 --proxy 10.0.0.2,10.0.0.3 --dry-run",
            "config language vi",
            "logs -f --since 1h",
            "change-host --mode split --public-host a.test",
        ] {
            let parse = |lang| {
                let argv = std::iter::once("fpostctl").chain(args.split(' '));
                let matches = command(lang).try_get_matches_from(argv).unwrap();
                format!("{:?}", Cli::from_arg_matches(&matches).unwrap())
            };
            assert_eq!(parse(Lang::Vi), parse(Lang::En), "{args}");
        }
    }

    #[test]
    fn errors_are_explained_in_vietnamese_only() {
        for (args, word) in [
            ("nope", "Không có lệnh này"),
            ("status --nope", "tùy chọn"),
            ("logs --since", "giá trị"),
            ("update --channel x", "giá trị"),
            ("config publish --none --allow-public", "cùng lúc"),
            ("config", "chưa đủ"),
            ("--json --json status", "lặp lại"),
        ] {
            let argv = std::iter::once("fpostctl").chain(args.split(' '));
            let err = command(Lang::Vi).try_get_matches_from(argv).unwrap_err();
            let sentence = explain(Lang::Vi, err.kind());
            assert!(
                sentence.contains(word),
                "{args}: {:?} {sentence}",
                err.kind()
            );
            assert_eq!(explain(Lang::En, err.kind()), "");
        }
        assert_eq!(explain(Lang::Vi, ErrorKind::Io), "Lệnh bạn nhập chưa đúng.");
        assert_eq!(explain(Lang::Vi, ErrorKind::DisplayHelp), "");
        assert_eq!(explain(Lang::Vi, ErrorKind::DisplayVersion), "");
    }
}
