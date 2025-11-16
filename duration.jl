using DataFrames, CSV, JSON3

df = CSV.read("data/main.csv", DataFrame)
dropmissing!(df, :metadata_path)

fns = df.metadata_path
js = JSON3.read.(read.(fns));
j = js[1]

Base.haskey(k) = v -> Base.haskey(v, k)

js2 = js[map(haskey(:duration), js)]; # if live rn, then there is a video without a duration
dur = sum(map(x->x.duration, js2))
dur/3600
