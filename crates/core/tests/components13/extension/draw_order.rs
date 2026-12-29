use super::*;

#[test]
fn picture_1396_moving_the_last_image_keeps_other_anchors_in_their_original_slots() {
    let dir = tempfile::tempdir().unwrap();
    for (move_pic, spaces) in [(false, false), (true, false), (true, true)] {
        let p = dir.path().join(format!("layers-{move_pic}-{spaces}.xlsx"));
        let mut w = Workbook::new_blank();
        let s = w.sheet_mut(0);
        s.name = "Data".into();
        let png = add_image(s);
        s.pictures[0].name = "pic1".into();
        s.pictures[0].rect = (0, 0, 2, 2);
        add_image(s);
        s.pictures[1].name = "pic2".into();
        s.pictures[1].rect = (6, 0, 8, 2);
        xlsx::save_atomic(&p, &w).unwrap();
        let draw = drawing(&p, "Data");
        let mut source = xml(&p, &draw);
        let doc = Document::parse(&source).unwrap();
        let end = doc
            .root_element()
            .children()
            .filter(|n| n.is_element())
            .next()
            .unwrap()
            .range()
            .end;
        let eq = if spaces { " = " } else { "=" };
        let cover = format!(
            r#"<xdr:twoCellAnchor xmlns:xdr="{XDR}" xmlns:a="{A}" xmlns:r="{REL}"><xdr:from><xdr:col>0</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>0</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from><xdr:to><xdr:col>2</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>2</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to><xdr:sp><xdr:nvSpPr><xdr:cNvPr id="99" name="cover"/><xdr:cNvSpPr/></xdr:nvSpPr><xdr:spPr><a:prstGeom prst="rect"><a:avLst/></a:prstGeom><a:blipFill><a:blip r:embed{eq}"rIdBackground"/><a:stretch><a:fillRect/></a:stretch></a:blipFill></xdr:spPr><xdr:txBody><a:bodyPr/><a:lstStyle/><a:p><a:r><a:t>approved</a:t></a:r></a:p></xdr:txBody></xdr:sp><xdr:clientData/></xdr:twoCellAnchor>"#
        );
        source.insert_str(end, &cover);
        Document::parse(&source).unwrap();
        append_entry(&p, &draw, source.as_bytes()).unwrap();
        replace(
            &p,
            &rels(&draw),
            "</Relationships>",
            &format!(
                r#"<Relationship Id="rIdBackground" Type="{REL}/image" Target="../media/background.png"/></Relationships>"#
            ),
        );
        append_entry(&p, "xl/media/background.png", &png).unwrap();
        let inspect = || {
            let owner = drawing(&p, "Data");
            let raw = xml(&p, &owner);
            let doc = Document::parse(&raw).unwrap();
            let names = doc
                .root_element()
                .children()
                .filter(|n| n.is_element())
                .filter_map(|n| {
                    n.descendants()
                        .find(|v| v.has_tag_name((XDR, "cNvPr")))
                        .and_then(|v| attr(v, "name"))
                })
                .collect::<Vec<_>>();
            assert_eq!(names, ["pic1", "cover", "pic2"], "spaces {spaces}");
            let fill = one(
                doc.descendants().filter(|e| e.has_tag_name((XDR, "sp"))),
                "cover",
            );
            let blip = one(
                fill.descendants().filter(|n| n.has_tag_name((A, "blip"))),
                "background",
            );
            let asset = related(
                &p,
                &owner,
                "image",
                Some(blip.attribute((REL, "embed")).unwrap()),
            );
            assert_eq!(read_part_file(&p, &asset).unwrap(), png);
            raw[fill.range()].to_owned()
        };
        let prior = inspect();
        let mut model = checked_load(&p);
        let dest = if move_pic {
            (8, 0, 10, 2)
        } else {
            (6, 0, 8, 2)
        };
        let sh = model.sheet_mut(0);
        assert_eq!(sh.pictures.len(), 2);
        assert_eq!(sh.textboxes.len(), 1);
        if move_pic {
            sh.pictures[1].rect = dest;
            sh.pictures_dirty = true;
        }
        for step in [12., 13.] {
            model.sheet_mut(0).set(1, 8, number(step));
            model.dirty = true;
            save(&p, &mut model);
            assert_eq!(inspect(), prior);
            let saved = checked_load(&p);
            assert_eq!(saved.sheet(0).value(1, 8), Value::Number(step));
            assert_eq!(saved.sheet(0).textboxes.len(), 1);
            assert_eq!(saved.sheet(0).pictures.len(), 2);
            assert_eq!(saved.sheet(0).pictures[1].rect, dest);
        }
    }
}
