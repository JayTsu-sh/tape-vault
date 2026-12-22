FROM nginx:alpine

ENV LTFSD_UPSTREAM=127.0.0.1:7400 \
    NGINX_ENVSUBST_FILTER=LTFSD_UPSTREAM

RUN rm -f /etc/nginx/conf.d/default.conf

COPY deploy/nginx.conf.template /etc/nginx/templates/default.conf.template
COPY dist/ /usr/share/nginx/html/console/

EXPOSE 80
