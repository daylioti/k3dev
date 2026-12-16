FROM public.ecr.aws/docker/library/golang:1-alpine AS build
WORKDIR /src
COPY . .
RUN CGO_ENABLED=0 go build -ldflags "-s -w" -o /api .

FROM scratch
COPY --from=build /api /api
ENTRYPOINT ["/api"]
