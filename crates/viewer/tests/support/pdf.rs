use std::fmt::Write as _;

const ENORMOUS_IMAGE: &str = "/Type/XObject/Subtype/Image/Width 60000/Height 60000\
    /ColorSpace/DeviceGray/BitsPerComponent 1";

fn assemble(objects: &[String], trailer: &str) -> Vec<u8> {
    let mut text = String::from("%PDF-1.7\n");
    let mut places = Vec::new();
    for (ix, object) in objects.iter().enumerate() {
        places.push(text.len());
        write!(text, "{} 0 obj\n{object}\nendobj\n", ix + 1).expect("write to a string");
    }
    let table = text.len();
    let count = objects.len() + 1;
    write!(text, "xref\n0 {count}\n0000000000 65535 f \n").expect("write to a string");
    for place in places {
        writeln!(text, "{place:010} 00000 n ").expect("write to a string");
    }
    write!(
        text,
        "trailer\n<</Size {count}/Root 1 0 R{trailer}>>\nstartxref\n{table}\n%%EOF"
    )
    .expect("write to a string");
    text.into_bytes()
}

fn stream(keys: &str, data: &str) -> String {
    format!("<<{keys}/Length {}>>stream\n{data}\nendstream", data.len())
}

pub(crate) fn pdf_with(
    catalog: &str,
    pages: usize,
    on_page: impl Fn(usize) -> (String, String),
) -> Vec<u8> {
    let kids: Vec<String> = (0..pages).map(|ix| format!("{} 0 R", 4 + ix * 2)).collect();
    let kids = kids.join(" ");
    let mut objects = vec![
        format!("<</Type/Catalog/Pages 2 0 R{catalog}>>"),
        format!("<</Type/Pages/MediaBox[0 0 612 792]/Kids[{kids}]/Count {pages}>>"),
        stream(ENORMOUS_IMAGE, "0"),
    ];
    for ix in 0..pages {
        let (keys, content) = on_page(ix);
        objects.push(format!(
            "<</Type/Page/Parent 2 0 R/Contents {} 0 R{keys}>>",
            5 + ix * 2
        ));
        objects.push(stream("", &content));
    }
    assemble(&objects, "")
}

pub(crate) fn plain_pdf(pages: usize) -> Vec<u8> {
    pdf_with("", pages, |_| {
        (String::new(), "0 0 1 rg 100 492 300 200 re f".to_owned())
    })
}

pub(crate) fn locked_pdf() -> Vec<u8> {
    let secret = "00".repeat(32);
    let trailer =
        format!("/ID[<00><00>]/Encrypt<</Filter/Standard/V 1/R 2/P -4/O<{secret}>/U<{secret}>>>");
    let objects = [
        "<</Type/Catalog/Pages 2 0 R>>".to_owned(),
        "<</Type/Pages/Kids[3 0 R]/Count 1>>".to_owned(),
        "<</Type/Page/Parent 2 0 R/MediaBox[0 0 612 792]>>".to_owned(),
    ];
    assemble(&objects, &trailer)
}
