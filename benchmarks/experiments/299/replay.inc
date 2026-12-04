fn main() {
    for filename in std::env::args().skip(1) {
        let input = std::fs::read_to_string(&filename).unwrap();
        let rows: Vec<_> = input
            .lines()
            .map(|line| annotated_message(line).unwrap())
            .collect();
        println!("{filename} {:?}", parameter_scores(&rows));
        let mut miner = drain::Drain::default();
        let ids: Vec<_> = rows.iter().map(|row| miner.add(&row.message)).collect();
        let templates = miner.templates();
        for (row, id) in rows.iter().zip(ids) {
            let prediction = id.map(|id| {
                (
                    id,
                    drain::text(&templates[id]),
                    miner.params(id, &row.message),
                )
            });
            println!("{:?} {:?}", row.spans, prediction);
        }
    }
}
