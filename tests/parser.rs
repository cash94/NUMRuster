use numruster::parser;
use serde_json::Value;

#[test]
fn matches_go_reference_html_and_json() {
    let page = parser::page(include_str!("fixtures/list.html"), "1").unwrap();
    assert_eq!(page.last_page, 1);
    let mut rust = serde_json::to_value(&page.items).unwrap();
    let go: Value = serde_json::from_str(include_str!("fixtures/list.go.json")).unwrap();
    for (item, reference) in rust
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .zip(go.as_array().unwrap())
    {
        // Reference was captured in UTC. The app uses the server's local midnight.
        let stamp = item["CreateDate"].as_str().unwrap();
        stamp.parse::<jiff::Timestamp>().unwrap();
        assert_eq!(
            &stamp[..19],
            &reference["CreateDate"].as_str().unwrap()[..19]
        );
        item["CreateDate"] = reference["CreateDate"].clone();
    }
    assert_eq!(rust, go);
}

#[test]
fn handles_irregular_markup_and_skips_broken_rows() {
    let html = r#"
      <title>Rutor.info</title>
      <script>let txt = "<div id='index'>";</script>
      <DIV id=index><table>
        <tr><td>bad</td></tr>
        <tr><td>13&nbsp;Мар 2024</td><td>
          <a class="example" href='magnet:?xt=urn:btih:A1&amp;dn=ok'></a>
          <a data-test='a > b' href='/torrent/1'>Мир [S01] / World (2022-2024) WEB-DL 720p | P</a>
        </td><td>5 GB</td><td><b>20</b><i>10</i></td></tr>
      </table></DIV>
      <a href='/browse/8/7/0/0'>more</a>
      <a href='/browse/9/1/0/0'>ignore</a>"#;
    let page = parser::page(html, "7").unwrap();
    assert_eq!(page.last_page, 8);
    assert_eq!(page.items.len(), 1);
    let row = &page.items[0];
    assert_eq!(
        (row.name.as_str(), row.categories.as_str()),
        ("Мир", "CartoonSeries")
    );
    assert_eq!(
        (row.year, row.video_quality, row.audio_quality),
        (2022, 100, 202)
    );
    assert_eq!((row.seed, row.peer), (20, 10));
    assert_eq!(row.display_date(), "13.03.2024");
}

#[test]
fn distinguishes_all_tracker_categories_and_preserves_slashed_titles() {
    let original = include_str!("fixtures/list.html");
    let cases = [
        ("1", "Movie", "Movie"),
        ("5", "Movie", "Movie"),
        ("4", "Series", "Series"),
        ("16", "Series", "Series"),
        ("12", "DocMovie", "DocSeries"),
        ("6", "TVShow", "TVShow"),
        ("7", "CartoonMovie", "CartoonSeries"),
        ("10", "Anime", "Anime"),
        ("17", "Movie", "Movie"),
        ("13", "TVShow", "TVShow"),
        ("15", "TVShow", "TVShow"),
    ];
    let html = original
        .replace("Ёлки / Pines", "З/Л/О 94 / V/H/S/94")
        .replace("Снег и лёд (2025)", "Снег и лёд [Сезон 2] (2024–2025)");
    assert_eq!(cases.map(|c| c.0), parser::CATEGORIES);
    for (id, standalone, series) in cases {
        let rows = parser::page(&html, id).unwrap().items;
        assert_eq!(rows[0].categories, standalone, "category {id}");
        assert_eq!(rows[1].categories, series, "category {id}");
        assert_eq!(rows[0].name, "З/Л/О 94");
        assert_eq!(rows[0].aliases(), ["V/H/S/94"]);
        assert_eq!(rows[1].name, "Снег и лёд");
        assert_eq!(rows[1].year, 2024);
    }
}

#[test]
fn extracts_only_ids_from_the_details_table() {
    let ids = parser::external_ids(
        r#"
    <table id="details">
        <a href='https://www.imdb.com/title/tt123456/?ref_=example'>IMDB</a>
        <a href='https://www.kinopoisk.ru/film/123/'>KP</a>
    </table>
    <a href='https://www.imdb.com/title/tt999/'>ignored</a>"#,
    );
    assert_eq!(ids, ("tt123456".into(), "123".into()));
    assert!(parser::page("<html>Error</html>", "7").is_err());
}

#[test]
fn matches_go_result_order_for_twenty_reference_queries() {
    use numruster::{model::Torrent, search::Catalog};
    use serde::Deserialize;
    use std::{collections::BTreeMap, sync::Arc};
    #[derive(Deserialize)]
    struct SearchGolden {
        rows: Vec<Torrent>,
        queries: BTreeMap<String, Vec<String>>,
    }
    let fixture: SearchGolden =
        serde_json::from_str(include_str!("fixtures/search.go.json")).unwrap();
    let catalog = Catalog::new(fixture.rows.into_iter().map(Arc::new).collect());
    assert_eq!(fixture.queries.len(), 20);
    for (query, expected) in fixture.queries {
        let hashes: Vec<_> = catalog
            .find(&query)
            .into_iter()
            .map(|row| row.hash.as_str())
            .collect();
        assert_eq!(hashes, expected, "query {query}");
    }
}
